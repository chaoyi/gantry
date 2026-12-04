use std::collections::{HashMap, HashSet, VecDeque};

use indexmap::{IndexMap, IndexSet};
use petgraph::Direction::{Incoming, Outgoing};
use petgraph::algo::toposort;
use petgraph::graph::{DiGraph, NodeIndex};

use crate::config::GantryConfig;
use crate::error::{GantryError, Result};
use crate::model::{PendingReason, ProbeRef, ProbeState, RedReason, ServiceRuntime, ServiceState};

pub struct DependencyGraph {
    /// Health edges, from each `depends_on` probe to its dependent.
    depends_on_graph: DiGraph<ProbeRef, ()>,
    probe_to_node: HashMap<ProbeRef, NodeIndex>,
    probe_topo_order: Vec<ProbeRef>,
    target_graph: DiGraph<String, ()>,
    tgt_to_node: HashMap<String, NodeIndex>,
}

impl DependencyGraph {
    pub fn build(config: &GantryConfig) -> Result<Self> {
        let mut start_after_graph = DiGraph::new();
        let mut svc_to_node = HashMap::new();

        // Add service nodes
        for svc_name in config.services.keys() {
            let idx = start_after_graph.add_node(svc_name.clone());
            svc_to_node.insert(svc_name.clone(), idx);
        }

        // Add start_after edges: if service B has start_after [A.probe],
        // then A -> B (A must start before B)
        for (svc_name, svc_config) in &config.services {
            let to_idx = svc_to_node[svc_name];
            for probe_str in &svc_config.start_after {
                let probe_ref = ProbeRef::parse(probe_str).ok_or_else(|| {
                    GantryError::Validation(format!(
                        "invalid probe reference in start_after: {probe_str}"
                    ))
                })?;
                let from_idx = svc_to_node.get(&probe_ref.service).ok_or_else(|| {
                    GantryError::Validation(format!(
                        "service '{}' in start_after of '{}' does not exist",
                        probe_ref.service, svc_name
                    ))
                })?;
                start_after_graph.add_edge(*from_idx, to_idx, ());
            }
        }

        // Validate start_after is a DAG
        toposort(&start_after_graph, None).map_err(|cycle| {
            let node = &start_after_graph[cycle.node_id()];
            GantryError::Validation(format!(
                "start_after has a cycle involving service '{node}'"
            ))
        })?;

        // Build depends_on graph (probe -> probe)
        let mut depends_on_graph = DiGraph::new();
        let mut probe_to_node = HashMap::new();

        for (svc_name, svc_config) in &config.services {
            for probe_name in svc_config.probes.keys() {
                let probe = ProbeRef::new(svc_name, probe_name);
                let idx = depends_on_graph.add_node(probe.clone());
                probe_to_node.insert(probe, idx);
            }
        }
        let node_of =
            |key: &str| ProbeRef::parse(key).and_then(|probe| probe_to_node.get(&probe).copied());

        for (svc_name, svc_config) in &config.services {
            for (probe_name, probe_entry) in &svc_config.probes {
                let to_idx = probe_to_node[&ProbeRef::new(svc_name, probe_name)];
                for dep_str in &probe_entry.depends_on {
                    let from_idx = node_of(dep_str).ok_or_else(|| {
                        GantryError::Validation(format!(
                            "probe '{dep_str}' in depends_on of '{svc_name}.{probe_name}' does not exist"
                        ))
                    })?;
                    depends_on_graph.add_edge(from_idx, to_idx, ());
                }
            }
        }

        for (name, service) in &config.services {
            for gate in &service.start_after {
                if node_of(gate).is_none() {
                    return Err(GantryError::Validation(format!(
                        "service '{name}' references unknown start_after probe '{gate}'"
                    )));
                }
            }
        }

        // Validate depends_on is a DAG (no cycles) and compute topo order
        let probe_topo_order = match toposort(&depends_on_graph, None) {
            Ok(order) => order
                .into_iter()
                .map(|idx| depends_on_graph[idx].clone())
                .collect(),
            Err(cycle) => {
                let node = &depends_on_graph[cycle.node_id()];
                return Err(GantryError::Validation(format!(
                    "depends_on has a cycle involving probe '{node}'"
                )));
            }
        };

        // Build and validate target depends_on DAG (no cycles) via petgraph
        let mut target_graph = DiGraph::<String, ()>::new();
        let mut tgt_to_node: HashMap<String, NodeIndex> = HashMap::new();
        for tgt_name in config.targets.keys() {
            let idx = target_graph.add_node(tgt_name.clone());
            tgt_to_node.insert(tgt_name.clone(), idx);
        }
        for (tgt_name, tgt_config) in &config.targets {
            let to_idx = tgt_to_node[tgt_name];
            for dep in &tgt_config.depends_on {
                if let Some(&from_idx) = tgt_to_node.get(dep) {
                    target_graph.add_edge(from_idx, to_idx, ());
                }
            }
        }
        if let Err(cycle) = toposort(&target_graph, None) {
            let node = &target_graph[cycle.node_id()];
            return Err(GantryError::Validation(format!(
                "target depends_on has a cycle involving target '{node}'"
            )));
        }

        // Validate all target probe references
        for (tgt_name, tgt_config) in &config.targets {
            for probe_str in &tgt_config.probes {
                if node_of(probe_str).is_none() {
                    return Err(GantryError::Validation(format!(
                        "target '{tgt_name}' references unknown probe '{probe_str}'"
                    )));
                }
            }
            for dep_tgt in &tgt_config.depends_on {
                if !config.targets.contains_key(dep_tgt) {
                    return Err(GantryError::Validation(format!(
                        "target '{tgt_name}' depends on unknown target '{dep_tgt}'"
                    )));
                }
            }
        }

        Ok(Self {
            depends_on_graph,
            probe_to_node,
            probe_topo_order,
            target_graph,
            tgt_to_node,
        })
    }

    /// Every probe in dependency order: a probe's dependencies come before it.
    pub fn probe_topo_order(&self) -> &[ProbeRef] {
        &self.probe_topo_order
    }

    /// The probes whose health depends directly on `probe`.
    pub fn dependents<'a>(
        &'a self,
        probe: &ProbeRef,
    ) -> impl Iterator<Item = &'a ProbeRef> + use<'a> {
        let graph = &self.depends_on_graph;
        self.probe_to_node
            .get(probe)
            .into_iter()
            .flat_map(move |&node| graph.neighbors_directed(node, Outgoing))
            .map(move |idx| &graph[idx])
    }

    /// Propagate state change downstream through depends_on edges (BFS).
    /// Red source → dependents go Red; non-Red source → dependents go Pending.
    /// Only affects Green dependents (and Pending dependents when propagating Red).
    pub fn propagate_pending(
        &self,
        source: &ProbeRef,
        services: &mut IndexMap<String, ServiceRuntime>,
        changes: &mut Vec<(ProbeRef, ProbeState, ProbeState)>,
    ) {
        let mut queue = VecDeque::from([source.clone()]);
        let mut visited = HashSet::from([source.clone()]);
        // Track probes that are "effectively red" for propagation purposes,
        // including stopped service probes whose state wasn't changed.
        let mut effectively_red = HashSet::new();
        if services
            .get(&source.service)
            .and_then(|svc| svc.probes.get(&source.probe))
            .is_some_and(|probe| probe.state.is_red())
        {
            effectively_red.insert(source.clone());
        }

        while let Some(current) = queue.pop_front() {
            let source_is_red = effectively_red.contains(&current);
            for dependent in self.dependents(&current) {
                if !visited.insert(dependent.clone()) {
                    continue;
                }
                let Some(svc) = services.get_mut(&dependent.service) else {
                    continue;
                };
                let svc_running = matches!(svc.state, ServiceState::Running);
                if let Some(probe) = svc.probes.get_mut(&dependent.probe)
                    && (probe.state.is_green() || (source_is_red && probe.state.is_pending()))
                {
                    // A stopped service's probe keeps its state but carries
                    // red-ness forward.
                    if source_is_red {
                        effectively_red.insert(dependent.clone());
                    }
                    if svc_running {
                        let propagate_as = if source_is_red {
                            ProbeState::Red(RedReason::DepRed {
                                dep: current.clone(),
                            })
                        } else {
                            ProbeState::Pending(PendingReason::DepNotReady {
                                dep: current.clone(),
                            })
                        };
                        let prev = std::mem::replace(&mut probe.state, propagate_as.clone());
                        tracing::debug!(
                            "prb [{dependent}] → {} (dep {current})",
                            propagate_as.as_str()
                        );
                        changes.push((dependent.clone(), propagate_as, prev));
                    }
                    // Always continue walking through stopped services
                    queue.push_back(dependent.clone());
                }
            }
        }
    }

    /// Recovery propagation: when a probe goes green, walk reverse dependents
    /// and mark them Pending(DepRecovered) for re-checking.
    ///
    /// Green is transitive — if a dep fluctuated, all downstream must re-verify.
    /// Skip: Pending (already queued), ProbeFailed (own failure), stopped services.
    /// Recover: Green, Red(DepRed), Red(Stopped), Red(ContainerDied) on running services,
    /// unless another dependency is still red.
    pub fn propagate_recovery(
        &self,
        source: &ProbeRef,
        services: &mut IndexMap<String, ServiceRuntime>,
        changes: &mut Vec<(ProbeRef, ProbeState, ProbeState)>,
    ) {
        let mut queue = VecDeque::from([source.clone()]);
        let mut visited = HashSet::from([source.clone()]);

        while let Some(current) = queue.pop_front() {
            for dependent in self.dependents(&current) {
                if !visited.insert(dependent.clone()) {
                    continue;
                }
                let Some(svc) = services.get(&dependent.service) else {
                    continue;
                };
                let Some(probe) = svc.probes.get(&dependent.probe) else {
                    continue;
                };
                if svc.state != ServiceState::Running
                    || probe.state.is_pending()
                    || probe.state.is_probe_failed()
                {
                    continue;
                }
                let other_red = probe.depends_on.iter().any(|dep| {
                    *dep != current
                        && services
                            .get(&dep.service)
                            .and_then(|s| s.probes.get(&dep.probe))
                            .is_some_and(|p| p.state.is_red())
                });
                if other_red {
                    continue;
                }

                let recovered = ProbeState::Pending(PendingReason::DepRecovered {
                    dep: current.clone(),
                });
                let probe = &mut services[&dependent.service].probes[&dependent.probe];
                let prev = std::mem::replace(&mut probe.state, recovered.clone());
                tracing::debug!("prb [{dependent}] → pending (dep {current} recovered)");
                changes.push((dependent.clone(), recovered, prev));
                queue.push_back(dependent.clone());
            }
        }
    }

    /// The probes selected by a target and its dependency targets, including
    /// the health prerequisites of those probes. Startup gates are conditional
    /// on a service actually needing a start in a particular request.
    pub fn flatten_target(&self, name: &str, config: &GantryConfig) -> Vec<ProbeRef> {
        let mut roots = Vec::new();
        if let Some(&start) = self.tgt_to_node.get(name) {
            let reversed = petgraph::visit::Reversed(&self.target_graph);
            let mut bfs = petgraph::visit::Bfs::new(&reversed, start);
            while let Some(node) = bfs.next(&reversed) {
                let target = &config.targets[&self.target_graph[node]];
                roots.extend(target.probes.iter().filter_map(|key| ProbeRef::parse(key)));
            }
        }
        self.health_closure(roots)
    }

    pub fn health_closure(&self, roots: Vec<ProbeRef>) -> Vec<ProbeRef> {
        let mut queue = VecDeque::from(roots);
        let mut seen = IndexSet::new();
        while let Some(probe) = queue.pop_front() {
            let node = self.probe_to_node[&probe];
            if seen.insert(probe) {
                queue.extend(
                    self.depends_on_graph
                        .neighbors_directed(node, Incoming)
                        .map(|dep| self.depends_on_graph[dep].clone()),
                );
            }
        }
        seen.into_iter().collect()
    }

    /// Set the initial health of running services in probe dependency order.
    pub fn initialize_probe_states(&self, services: &mut IndexMap<String, ServiceRuntime>) {
        for pr in &self.probe_topo_order {
            if services[&pr.service].state != ServiceState::Running {
                continue;
            }
            services[&pr.service].probes[&pr.probe].state =
                initial_probe_state(pr, services, PendingReason::Unchecked);
        }
    }
}

/// Until this run is checked, its readiness can already be blocked by an
/// observed health dependency. A start_after edge only controls starting.
pub(crate) fn initial_probe_state(
    pr: &ProbeRef,
    services: &IndexMap<String, ServiceRuntime>,
    pending: PendingReason,
) -> ProbeState {
    let probe = &services[&pr.service].probes[&pr.probe];
    match probe
        .depends_on
        .iter()
        .find(|dep| services[&dep.service].probes[&dep.probe].state.is_red())
    {
        Some(dep) => ProbeState::Red(RedReason::DepRed { dep: dep.clone() }),
        None => ProbeState::Pending(pending),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RuntimeState;
    use crate::testing::{DB_APP, config, dep_red, failed, green, runtime};

    /// web and app start after db, app also after redis. Their health
    /// depends on db's, and app.http also on app.init and redis's.
    const DEMO: &str = r#"
services:
  db:
    container: db
    probes:
      port:
        probe: { type: tcp, port: 5432, timeout: 10s }
      accepting:
        probe: { type: log, success: "ready", timeout: 10s }
        depends_on: [db.port]
  redis:
    container: redis
    probes:
      port:
        probe: { type: tcp, port: 6379, timeout: 10s }
  web:
    container: web
    start_after: [db.ready]
    probes:
      http:
        probe: { type: tcp, port: 80, timeout: 10s }
        depends_on: [db.ready]
  app:
    container: app
    start_after: [db.ready, redis.ready]
    probes:
      init:
        probe: { type: log, success: "connected", timeout: 10s }
        depends_on: [db.ready]
      http:
        probe: { type: tcp, port: 8080, timeout: 10s }
        depends_on: [app.init, redis.ready]
targets:
  full:
    probes: [app.ready, web.ready]
"#;

    fn pr(key: &str) -> ProbeRef {
        ProbeRef::parse(key).unwrap()
    }

    /// A failed check marks its probe red and propagates downstream, as
    /// `ops::apply_probe_result` does.
    fn fail(graph: &DependencyGraph, state: &mut RuntimeState, key: &str) {
        state.set(key, failed("connection refused"));
        graph.propagate_pending(&pr(key), &mut state.services, &mut Vec::new());
    }

    #[test]
    fn fixture_configs_parse_and_build() {
        for yaml in [
            include_str!("../../../tests/fixtures/demo/gantry.yaml"),
            include_str!("../../../tests/fixtures/timeout/gantry.yaml"),
        ] {
            let config = GantryConfig::parse(yaml).unwrap();
            DependencyGraph::build(&config).unwrap();
        }
    }

    #[test]
    fn build_graph_valid() {
        let (graph, _) = runtime(DB_APP);
        let order: Vec<_> = graph
            .probe_topo_order()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(order, ["db.port", "db.ready", "app.http", "app.ready"]);
    }

    #[test]
    fn detect_start_after_cycle() {
        let yaml = r#"
services:
  a:
    container: a
    start_after: [b.ready]
    probes:
      ready:
        probe:
          type: meta
  b:
    container: b
    start_after: [a.ready]
    probes:
      ready:
        probe:
          type: meta
targets:
  t:
    probes: [a.ready]
"#;
        let config = config(yaml);
        let result = DependencyGraph::build(&config);
        assert!(result.is_err());
    }

    #[test]
    fn detect_depends_on_cycle() {
        let yaml = r#"
services:
  a:
    container: a
    probes:
      x:
        probe: { type: tcp, port: 1, timeout: 1s }
        depends_on: [a.y]
      y:
        probe: { type: tcp, port: 2, timeout: 1s }
        depends_on: [a.x]
targets:
  t:
    probes: [a.x]
"#;
        let config = config(yaml);
        let err = DependencyGraph::build(&config).err().expect("should fail");
        assert!(
            err.to_string().contains("depends_on has a cycle"),
            "expected depends_on cycle error, got: {err}"
        );
    }

    #[test]
    fn detect_target_depends_on_cycle() {
        let yaml = r#"
services:
  a:
    container: a
    probes:
      ready:
        probe: { type: meta }
targets:
  t1:
    probes: [a.ready]
    depends_on: [t2]
  t2:
    probes: [a.ready]
    depends_on: [t1]
"#;
        let config = config(yaml);
        let err = DependencyGraph::build(&config).err().expect("should fail");
        assert!(
            err.to_string().contains("target depends_on has a cycle"),
            "expected target cycle error, got: {err}"
        );
    }

    #[test]
    fn flatten_target_with_deps() {
        let yaml = r#"
services:
  db:
    container: db
    probes:
      ready:
        probe:
          type: meta
  app:
    container: app
    probes:
      ready:
        probe:
          type: meta
targets:
  db-ready:
    probes: [db.ready]
  integration:
    probes: [app.ready]
    depends_on: [db-ready]
"#;
        let config = config(yaml);
        let graph = DependencyGraph::build(&config).unwrap();
        let probes = graph.flatten_target("integration", &config);
        assert_eq!(probes.len(), 2);
        assert!(probes.contains(&ProbeRef::new("app", "ready")));
        assert!(probes.contains(&ProbeRef::new("db", "ready")));
    }

    #[test]
    fn target_health_excludes_start_only_gates() {
        // A cold start must discover both gates at request time. An already
        // running app can be checked without db or redis.
        let yaml = r#"
services:
  redis:
    container: redis-1
    probes:
      port:
        probe: { type: tcp, port: 6379, timeout: 5s }
  db:
    container: db-1
    start_after: [redis.port]
    probes:
      port:
        probe: { type: tcp, port: 5432, timeout: 5s }
      ready:
        probe: { type: log, success: "ready", timeout: 5s }
        depends_on: [db.port]
  app:
    container: app-1
    start_after: [db.ready]
    probes:
      http:
        probe: { type: tcp, port: 8080, timeout: 5s }
targets:
  t:
    probes: [app.http]
"#;
        let config = config(yaml);
        let graph = DependencyGraph::build(&config).unwrap();
        let probes = graph.flatten_target("t", &config);
        assert_eq!(probes, vec![ProbeRef::new("app", "http")]);
    }

    #[test]
    fn pending_propagation() {
        let (graph, mut state) = green(DB_APP);

        // Mark db.port as red
        fail(&graph, &mut state, "db.port");

        // db.port should be red
        assert!(state.probe("db.port").is_red());
        // db.ready depends on db.port -> red (source is red)
        assert!(state.probe("db.ready").is_red());
        // app.http depends on db.ready -> red (transitive from red source)
        assert!(state.probe("app.http").is_red());
        // app.ready depends on app.http -> red
        assert!(state.probe("app.ready").is_red());
    }

    #[test]
    fn recovery_propagation() {
        let (graph, mut state) = green(DB_APP);

        // Mark db.port as red (simulates stop) → propagates pending downstream
        fail(&graph, &mut state, "db.port");
        assert!(state.probe("app.http").is_red());

        // Now db.port recovers to green → recovery propagation
        state.set("db.port", ProbeState::Green);
        let mut recovery = Vec::new();
        graph.propagate_recovery(&pr("db.port"), &mut state.services, &mut recovery);

        // Reset app.http to Red(DepRed) — simulating dep chain still blocked
        state.set("app.http", dep_red("db.ready"));

        // Simulate db.ready also recovers
        state.set("db.ready", ProbeState::Green);
        let mut recovery2 = Vec::new();
        graph.propagate_recovery(&pr("db.ready"), &mut state.services, &mut recovery2);

        // app.http was red → now pending (recovery propagation)
        assert!(state.probe("app.http").is_pending());
        assert!(
            recovery2
                .iter()
                .any(|(pr, new, _)| pr.to_string() == "app.http" && new.is_pending())
        );
    }

    #[test]
    fn recovery_invalidates_green_dependents() {
        // Green is transitive — if a dep recovered, all downstream must re-verify.
        let (graph, mut state) = green(DB_APP);

        let mut changes = Vec::new();
        graph.propagate_recovery(&pr("db.port"), &mut state.services, &mut changes);

        // Green dependents become pending — dep fluctuated, must re-verify
        assert!(state.probe("db.ready").is_pending());
        assert!(state.probe("app.http").is_pending());
    }

    #[test]
    fn test_probe_topo_order_deps_before_dependents() {
        let (graph, _) = runtime(DEMO);
        let order = graph.probe_topo_order();

        // Helper: position in topo order
        let pos = |key: &str| {
            order
                .iter()
                .position(|k| k == &pr(key))
                .unwrap_or(usize::MAX)
        };

        // db.port before db.accepting (accepting depends on port)
        assert!(
            pos("db.port") < pos("db.accepting"),
            "db.port should come before db.accepting"
        );
        // db.port before db.ready (ready depends on port + accepting)
        assert!(pos("db.port") < pos("db.ready"));
        // db.ready before web.http (web.http depends on db.ready)
        assert!(
            pos("db.ready") < pos("web.http"),
            "db.ready should come before web.http"
        );
        // db.ready before app.init (app.init depends on db.ready)
        assert!(
            pos("db.ready") < pos("app.init"),
            "db.ready should come before app.init"
        );
        // redis.ready before app.http (app.http depends on redis.ready)
        assert!(
            pos("redis.ready") < pos("app.http"),
            "redis.ready should come before app.http"
        );
        // app.init before app.http (app.http depends on app.init)
        assert!(
            pos("app.init") < pos("app.http"),
            "app.init should come before app.http"
        );
        // web.http before web.ready
        assert!(pos("web.http") < pos("web.ready"));
        // app.http before app.ready
        assert!(pos("app.http") < pos("app.ready"));
    }

    #[test]
    fn propagate_pending_only_from_non_green() {
        // Callers must only call propagate_pending for probes that are NOT green.
        // This test verifies the converge pattern: after restart, only propagate
        // from probes that are still pending/red, not from green ones.
        let (graph, mut state) = green(DEMO);

        // Simulate: web restarted, web.http is now green, web.ready is green.
        // Only propagate from probes that are NOT green (none in this case).
        let non_green: Vec<ProbeRef> = state.services["web"]
            .probes
            .values()
            .filter(|probe| !probe.state.is_green())
            .map(|probe| probe.probe_ref.clone())
            .collect();
        let mut changes = Vec::new();
        for probe in &non_green {
            graph.propagate_pending(probe, &mut state.services, &mut changes);
        }

        // Nothing should change — all probes are green, no propagation needed.
        assert!(changes.is_empty());
        assert!(state.probe("web.ready").is_green());
    }

    #[test]
    fn propagate_pending_from_red_probe_marks_dependents_pending() {
        // When a probe goes red, its green dependents should go pending.
        let (graph, mut state) = green(DEMO);

        // web.http goes red — propagate pending
        state.set("web.http", ProbeState::Red(RedReason::Stopped));
        let mut changes = Vec::new();
        graph.propagate_pending(&pr("web.http"), &mut state.services, &mut changes);

        // web.ready (depends on web.http, was green) → now RED (source is Red)
        assert!(state.probe("web.ready").is_red());
        assert!(
            changes
                .iter()
                .any(|(pr, new, _)| pr.to_string() == "web.ready" && new.is_red())
        );
    }

    #[test]
    fn dependents_are_the_direct_health_dependents() {
        let (graph, _) = runtime(DEMO);
        let dependents = |key: &str| -> Vec<String> {
            graph
                .dependents(&pr(key))
                .map(ToString::to_string)
                .collect()
        };

        // db.port → [db.accepting]
        let rev = dependents("db.port");
        assert!(rev.contains(&"db.accepting".to_string()));
        assert!(!rev.contains(&"web.http".to_string()));

        // db.ready → [web.http, app.init]
        let rev = dependents("db.ready");
        assert!(rev.contains(&"web.http".to_string()));
        assert!(rev.contains(&"app.init".to_string()));
        assert!(!rev.contains(&"app.http".to_string())); // app.http depends on app.init, not db.ready

        // redis.ready → [app.http]
        let rev = dependents("redis.ready");
        assert!(rev.contains(&"app.http".to_string()));
        assert!(!rev.contains(&"web.http".to_string())); // web doesn't depend on redis

        // app.http → [app.ready]
        let rev = dependents("app.http");
        assert!(rev.contains(&"app.ready".to_string()));
        assert!(!rev.contains(&"web.ready".to_string())); // web.ready doesn't depend on app.http

        // web.http → [web.ready]
        let rev = dependents("web.http");
        assert!(rev.contains(&"web.ready".to_string()));
    }

    #[test]
    fn recovery_propagation_does_not_cross_services_incorrectly() {
        let (graph, mut state) = green(DEMO);

        // Mark web.http as red (simulating it was red then its dep recovered)
        state.set("web.http", dep_red("db.ready"));

        // web.http recovers to green → propagate_recovery
        state.set("web.http", ProbeState::Green);
        let mut changes = Vec::new();
        graph.propagate_recovery(&pr("web.http"), &mut state.services, &mut changes);

        // web.ready should be pending (depends on web.http)
        assert!(state.probe("web.ready").is_pending());

        // app.ready should NOT be affected (doesn't depend on web.http)
        assert!(state.probe("app.ready").is_green());
        // app.http should NOT be affected
        assert!(state.probe("app.http").is_green());
    }

    #[test]
    fn red_propagates_to_pending_dependents() {
        // If app.http is pending and db.ready goes red, app.http should go red (not stay pending)
        let (graph, mut state) = runtime(DB_APP);
        state.all_running();
        state.set("app.http", ProbeState::Pending(PendingReason::Reprobing));
        state.set("db.ready", ProbeState::Green);

        fail(&graph, &mut state, "db.ready");

        assert!(
            state.probe("app.http").is_red(),
            "pending probe with red dep should become red"
        );
    }

    #[test]
    fn recovery_blocked_by_other_red_dep() {
        // app.http depends on app.init AND redis.ready.
        // app.init recovers, but redis.ready is still red.
        // app.http should stay red (not go pending).
        let (graph, mut state) = runtime(DEMO);
        state.all_running();
        for svc in state.services.values_mut() {
            for probe in svc.probes.values_mut() {
                probe.state = ProbeState::Red(RedReason::Stopped);
            }
        }

        state.set("app.init", ProbeState::Green);
        let mut changes = Vec::new();
        graph.propagate_recovery(&pr("app.init"), &mut state.services, &mut changes);

        assert!(
            state.probe("app.http").is_red(),
            "should stay red when another dep is still red"
        );
    }

    // ── initialize_probe_states tests ──

    #[test]
    fn init_probes_all_running_no_deps() {
        // db and redis have no start_after deps, both running → probes become Pending(Unchecked)
        let (graph, mut state) = runtime(DEMO);
        state.all_running();
        graph.initialize_probe_states(&mut state.services);
        // All probes should be Pending(Unchecked)
        for (svc_name, svc) in &state.services {
            for (probe_name, probe) in &svc.probes {
                assert!(
                    probe.state.is_pending(),
                    "{svc_name}.{probe_name} should be pending but is {:?}",
                    probe.state
                );
            }
        }
    }

    #[test]
    fn init_probes_stopped_service_stays_red() {
        let (graph, mut state) = runtime(DEMO);
        // Leave all services stopped (default)
        graph.initialize_probe_states(&mut state.services);
        for (svc_name, svc) in &state.services {
            for (probe_name, probe) in &svc.probes {
                assert!(
                    probe.state.is_red(),
                    "{svc_name}.{probe_name} should be red but is {:?}",
                    probe.state
                );
            }
        }
    }

    #[test]
    fn init_probes_running_with_stopped_dep() {
        // web depends on db (start_after: [db.ready]).
        // db is stopped, web is running → web probes stay Red
        let (graph, mut state) = runtime(DEMO);
        // Only web is running, db is stopped
        state.services["web"].state = ServiceState::Running;
        graph.initialize_probe_states(&mut state.services);
        for (probe_name, probe) in &state.services["web"].probes {
            assert!(
                probe.state.is_red(),
                "web.{probe_name} should be red (dep db is stopped) but is {:?}",
                probe.state
            );
        }
    }

    #[test]
    fn init_probes_partial_running() {
        let (graph, mut state) = runtime(DEMO);
        for name in ["db", "web", "app"] {
            state.services[name].state = ServiceState::Running;
        }
        graph.initialize_probe_states(&mut state.services);

        for name in ["db", "web"] {
            assert!(
                state.services[name]
                    .probes
                    .values()
                    .all(|p| p.state.is_pending())
            );
        }
        // app.init requires db.ready. Only app.http and its aggregate need redis.
        assert!(state.probe("app.init").is_pending());
        assert!(state.probe("app.http").is_red());
        assert!(state.probe("app.ready").is_red());
    }

    #[test]
    fn init_probes_crashed_stays_red() {
        let (graph, mut state) = runtime(DEMO);
        state.services["db"].state = ServiceState::Crashed;
        graph.initialize_probe_states(&mut state.services);
        for probe in state.services["db"].probes.values() {
            assert!(probe.state.is_red(), "crashed service probe should be red");
        }
    }

    #[test]
    fn target_requires_dependent_targets_green() {
        let yaml = r#"
services:
  db:
    container: db-1
    probes:
      port:
        probe: { type: tcp, port: 5432, timeout: 10s }
  app:
    container: app-1
    probes:
      http:
        probe: { type: tcp, port: 8080, timeout: 10s }
targets:
  infra:
    probes: [db.port]
  full:
    probes: [app.http]
    depends_on: [infra]
"#;
        let (_, mut state) = runtime(yaml);
        state.all_running();

        // app.http green, but db.port red
        state.set("app.http", ProbeState::Green);
        state.set("app.ready", ProbeState::Green);
        state.set("db.port", ProbeState::Red(RedReason::Stopped));

        // full target should not be green (infra dep is red)
        let full_state = state.targets["full"].state(&state.services, &state.targets);
        assert!(
            !full_state.is_green(),
            "target should not be green when dependent target's probes are red"
        );
    }

    #[test]
    fn propagation_walks_through_stopped_service() {
        // db (stopped) → db.ready → app.http (running)
        // Stopping db should propagate red to app.http even though db is stopped.
        let (graph, mut state) = green(DB_APP);

        // Stop db — mark its probes red
        state.services["db"].state = ServiceState::Stopped;
        state.set("db.port", ProbeState::Red(RedReason::Stopped));

        // Propagate from db.port — should walk through db.ready (stopped) to reach app.http (running)
        let mut changes = Vec::new();
        graph.propagate_pending(&pr("db.port"), &mut state.services, &mut changes);

        // app.http must be red — the propagation walked through stopped db.ready
        assert!(
            state.probe("app.http").is_red(),
            "app.http should be red: propagation must walk through stopped service probes"
        );
        // app.ready depends on app.http → also red
        assert!(
            state.probe("app.ready").is_red(),
            "app.ready should be red transitively"
        );
        // db.ready state should NOT be changed (db is stopped)
        assert!(
            state.probe("db.ready").is_green(),
            "stopped service probe state should not be modified"
        );
    }

    #[test]
    fn recovery_skips_stopped_services() {
        // db is stopped, db.port recovers. Recovery should NOT cross into
        // stopped db — db.ready is on a stopped service, skip it.
        // app.http stays Red(DepRed) because db.ready is still Red(Stopped).
        // The has_other_red guard handles this correctly.
        let (graph, mut state) = runtime(DB_APP);

        state.all_running();
        state.services["db"].state = ServiceState::Stopped;

        for probe in state.services["db"].probes.values_mut() {
            probe.state = ProbeState::Red(RedReason::Stopped);
        }
        state.set("app.http", dep_red("db.ready"));

        // db.port recovers
        state.set("db.port", ProbeState::Green);
        let mut changes = Vec::new();
        graph.propagate_recovery(&pr("db.port"), &mut state.services, &mut changes);

        // app.http stays Red — db.ready is still Red(Stopped), recovery skipped stopped service
        assert!(
            state.probe("app.http").is_red(),
            "app.http should stay red — db is still stopped"
        );
        assert!(
            changes.is_empty(),
            "no changes — recovery can't cross stopped service"
        );
    }

    #[test]
    fn run_identity_unaffected_by_health_propagation() {
        let (graph, mut state) = green(DB_APP);

        let run = crate::docker::ContainerRun {
            id: "app-id".into(),
            started_at: chrono::Utc::now(),
        };
        state.services["app"].run = Some(run.clone());

        // Stop db, mark db.port red, propagate
        state.services["db"].state = ServiceState::Stopped;
        state.set("db.port", ProbeState::Red(RedReason::Stopped));
        let mut changes = Vec::new();
        graph.propagate_pending(&pr("db.port"), &mut state.services, &mut changes);

        assert_eq!(state.services["app"].run.as_ref(), Some(&run));
    }

    #[test]
    fn recovery_does_not_overwrite_probe_failed() {
        // app.http depends on db.ready. Both are on running services.
        // app.http fails its probe check → Red(ProbeFailed).
        // db.ready recovers → propagate_recovery should NOT overwrite app.http
        // because it failed for its own reason, not because of db.
        let (graph, mut state) = green(DB_APP);

        // app.http fails its own probe check
        state.set("app.http", failed("connection refused"));

        // db.ready recovers → propagate recovery
        let mut changes = Vec::new();
        graph.propagate_recovery(&pr("db.ready"), &mut state.services, &mut changes);

        // app.http must STILL be Red(ProbeFailed) — recovery can't fix a probe's own failure
        assert!(
            matches!(
                state.probe("app.http"),
                ProbeState::Red(RedReason::ProbeFailed(_))
            ),
            "recovery propagation must not overwrite ProbeFailed: got {:?}",
            state.probe("app.http")
        );
    }
}
