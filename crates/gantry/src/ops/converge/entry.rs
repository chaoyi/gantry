//! Entry inspection: which selected services run, need a start, or block the request.

use super::*;

impl Request<'_> {
    /// Inspect the selected services at entry. Only a service which needs a
    /// start brings its start_after probes (and their health dependencies) in.
    pub(super) async fn prepare(&mut self, admitted: chrono::DateTime<chrono::Utc>) {
        let state = self.state;
        let entry = {
            let runtime = state.runtime.read().await;
            runtime
                .services
                .iter()
                .map(|(name, svc)| (name.clone(), (svc.state, svc.generation)))
                .collect::<IndexMap<_, _>>()
        };
        loop {
            let names: Vec<_> = self
                .services
                .iter()
                .filter(|(_, svc)| matches!(svc, Service::Inspect))
                .map(|(name, _)| name.clone())
                .collect();
            if names.is_empty() {
                break;
            }
            // Drain the whole inspect wave before taking any coordinator lock.
            let results = futures::future::join_all(names.into_iter().map(|name| async move {
                let result = refresh_service(state, &name).await;
                (name, result)
            }))
            .await;
            let runtime = state.runtime.read().await;
            let current = &runtime.services;
            for (name, result) in results {
                let svc = &current[&name];
                let changed = result
                    .as_ref()
                    .is_ok_and(|observed| changed_at_entry(entry[&name], svc, observed, admitted));
                if changed {
                    self.services
                        .insert(name.clone(), Service::Unavailable(changed_run(&name, svc)));
                } else {
                    self.record_entry(name, result, svc.container_id());
                }
            }
        }
        if matches!(self.scope, Scope::Running) {
            // Independent stopped containers are outside reprobe/all. Keep a
            // stopped service when a running service selected one of its probes.
            self.services.retain(|name, service| {
                !matches!(service, Service::NotRunning(_))
                    || self.checks.keys().any(|pr| pr.service == *name)
            });
        }
    }

    pub(super) fn record_entry(
        &mut self,
        name: String,
        result: Result<Observation>,
        container_id: Option<&str>,
    ) {
        let service = match result {
            Err(e) => Service::Unavailable(format!("failed to inspect {name}: {e}")),
            Ok((ServiceState::Running, Some(run), generation)) => {
                if matches!(self.scope, Scope::Running) {
                    self.add_health_checks(self.readiness_probes(&name));
                } else if matches!(self.scope, Scope::Service(requested) if requested == name) {
                    self.activate_service_health();
                }
                Service::Running { generation, run }
            }
            Ok((ServiceState::Running, None, _)) => {
                Service::Unavailable(format!("{name} is missing its Docker run identity"))
            }
            Ok((_, _, _)) if self.may_start(&name) && container_id.is_none() => {
                let reason = format!("cannot start {name}: container not found");
                self.actions
                    .start_errors
                    .insert(name.clone(), reason.clone());
                Service::Unavailable(reason)
            }
            Ok((_, _, generation)) if self.may_start(&name) => {
                let gates = self.state.config.services[&name]
                    .start_after
                    .iter()
                    .map(|key| ProbeRef::parse(key).unwrap())
                    .collect();
                self.add_checks(gates);
                Service::WaitingToStart {
                    generation,
                    container_id: container_id.unwrap().into(),
                }
            }
            Ok((status, _, _)) => Service::NotRunning(status),
        };
        self.services.insert(name, service);
    }
}
