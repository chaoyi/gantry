//! Dispatch of starts and checks, and the handling of their completions.

use super::*;

impl Request<'_> {
    pub(super) async fn dispatch(&mut self, tasks: &mut Tasks) {
        let state = self.state;
        let passed: HashSet<_> = self
            .checks
            .iter()
            .filter(|(_, check)| **check == Check::Passed)
            .map(|(pr, _)| pr.clone())
            .collect();
        let mut runtime = state.runtime.write().await;
        let services = &mut runtime.services;
        for (name, service) in &mut self.services {
            let Service::WaitingToStart {
                generation,
                container_id,
            } = service
            else {
                continue;
            };
            let svc = &services[name];
            if !svc.start_after.iter().all(|dep| {
                passed.contains(dep) && services[&dep.service].probes[&dep.probe].state.is_green()
            }) {
                continue;
            }
            // Pin the exact container, including a created one with no StartedAt.
            let container = container_id.clone();
            let before = *generation;
            let gates = state.graph.health_closure(svc.start_after.clone());
            let gate_generations: IndexMap<_, _> = gates
                .iter()
                .map(|pr| (pr.service.clone(), services[&pr.service].generation))
                .collect();
            *service = Service::Starting {
                generation: before,
                container_id: container.clone(),
                acknowledged: false,
                issued_at: chrono::Utc::now(),
            };
            let name = name.clone();
            let state = Arc::clone(state);
            tasks.push(
                async move {
                    let result = async {
                        // Check the relevant runs again before the Docker mutation;
                        // a delayed event must not let stale gate evidence start a dependent.
                        let mut inspections = FuturesUnordered::new();
                        for dep in gate_generations.keys().chain(std::iter::once(&name)) {
                            inspections.push(refresh_service(&state, dep));
                        }
                        while let Some(result) = inspections.next().await {
                            result?;
                        }
                        {
                            let runtime = state.runtime.read().await;
                            let current = &runtime.services;
                            let svc = &current[&name];
                            if svc.state == ServiceState::Running
                                || before != svc.generation
                                || svc.container_id() != Some(&container)
                            {
                                return Err(GantryError::Operation(changed_run(&name, svc)));
                            }
                            for gate in &gates {
                                let dep = &current[&gate.service];
                                if dep.generation != gate_generations[&gate.service]
                                    || dep.state != ServiceState::Running
                                {
                                    return Err(GantryError::Operation(changed_run(
                                        &gate.service,
                                        dep,
                                    )));
                                }
                                if !dep.probes[&gate.probe].state.is_green() {
                                    return Err(GantryError::Operation(format!(
                                        "start_after {gate} no longer green"
                                    )));
                                }
                            }
                        }
                        state.docker.start_container(&container).await
                    }
                    .await;
                    Completion::Started(name, result)
                }
                .boxed(),
            );
        }
        for (pr, check) in &mut self.checks {
            if *check != Check::Waiting {
                continue;
            }
            let Service::Running { generation, run } = &self.services[&pr.service] else {
                continue;
            };
            let probe = &services[&pr.service].probes[&pr.probe];
            if !probe.depends_on.iter().all(|dep| {
                passed.contains(dep) && services[&dep.service].probes[&dep.probe].state.is_green()
            }) {
                continue;
            }
            let config = probe.probe_config.clone();
            let generation = *generation;
            let run = run.clone();
            let pr = pr.clone();
            *check = Check::Checking(generation);
            set_pending(
                state,
                services,
                &pr,
                PendingReason::Reprobing,
                &mut self.statuses,
            );
            let deadline = self.deadline;
            let mode = self.mode;
            let state = Arc::clone(state);
            tasks.push(
                async move {
                    let remaining = deadline.saturating_duration_since(Deadline::now());
                    let mut outcome = if config.is_meta() {
                        ProbeOutcome::immediate(ProbeResult::Ok { duration_ms: 0 })
                    } else if mode == Mode::Check {
                        crate::probe::run_single_attempt(
                            &state.docker,
                            &pr.service,
                            &run,
                            &config,
                            remaining,
                            &state.config.defaults,
                        )
                        .await
                    } else {
                        crate::probe::run_with_retry(
                            &state.docker,
                            &pr.service,
                            &run,
                            &config,
                            remaining,
                            &state.config.defaults,
                        )
                        .await
                    };
                    outcome.generation = generation;
                    let result = match refresh_service(&state, &pr.service).await {
                        Ok((ServiceState::Running, Some(current), actual))
                            if actual == generation && current == run =>
                        {
                            Ok(outcome)
                        }
                        Ok(_) => Err(GantryError::Operation(changed_run(
                            &pr.service,
                            &state.runtime.read().await.services[&pr.service],
                        ))),
                        Err(e) => Err(e),
                    };
                    Completion::Checked(pr, result)
                }
                .boxed(),
            );
        }
    }

    pub(super) async fn complete(
        &mut self,
        item: Completion,
        tasks: &mut Tasks,
    ) -> std::result::Result<(), String> {
        match item {
            Completion::Started(name, Ok(())) => {
                self.actions.started.push(name.clone());
                if let Service::Starting { acknowledged, .. } = &mut self.services[&name] {
                    *acknowledged = true;
                }
                self.release_start_gates();
                let state = Arc::clone(self.state);
                tasks.push(
                    async move {
                        let result = refresh_service(&state, &name).await;
                        Completion::InspectedStart(name, result)
                    }
                    .boxed(),
                );
            }
            Completion::Started(name, Err(e)) => {
                self.actions
                    .start_errors
                    .insert(name.clone(), e.to_string());
                let reason = format!("failed to start {name}: {e}");
                self.services
                    .insert(name, Service::Unavailable(reason.clone()));
                return Err(reason);
            }
            Completion::InspectedStart(name, result) => {
                let Service::Starting {
                    generation: before,
                    container_id,
                    issued_at,
                    ..
                } = &self.services[&name]
                else {
                    unreachable!()
                };
                let state = self.state;
                let runtime = state.runtime.read().await;
                let svc = &runtime.services[&name];
                match result {
                    Ok((ServiceState::Running, Some(run), generation))
                        if svc.generation == generation
                            && svc.run.as_ref() == Some(&run)
                            && confirms_start(svc, *before, container_id, *issued_at) =>
                    {
                        if matches!(self.scope, Scope::Service(requested) if requested == name) {
                            self.activate_service_health();
                        }
                        self.services
                            .insert(name, Service::Running { generation, run });
                    }
                    observation => {
                        let reason = match observation {
                            Err(e) => format!("failed to verify start of {name}: {e}"),
                            _ => changed_run(&name, svc),
                        };
                        self.services
                            .insert(name, Service::Unavailable(reason.clone()));
                        return Err(reason);
                    }
                }
            }
            Completion::Checked(pr, Ok(outcome)) => {
                let passed =
                    crate::ops::apply_probe_result(self.state, &pr, &outcome, &mut self.statuses)
                        .await;
                if !passed {
                    let why = match outcome.result {
                        ProbeResult::Failed { error, .. } => error,
                        _ => format!("{pr} or a dependency changed during the check"),
                    };
                    self.checks[&pr] = Check::Failed(why.clone());
                    return Err(format!("{pr}: {why}"));
                }
                self.checks[&pr] = Check::Passed;
                crate::ops::emit_svc_display_states(self.state).await;
            }
            Completion::Checked(pr, Err(e)) => {
                let reason = format!("could not verify run for {pr}: {e}");
                if let Check::Checking(generation) = self.checks[&pr] {
                    let mut failure = ProbeOutcome::immediate(ProbeResult::Failed {
                        error: reason.clone(),
                        duration_ms: 0,
                    });
                    failure.generation = generation;
                    crate::ops::apply_probe_result(self.state, &pr, &failure, &mut self.statuses)
                        .await;
                }
                self.checks[&pr] = Check::Failed(reason.clone());
                self.services
                    .insert(pr.service, Service::Unavailable(reason.clone()));
                return Err(reason);
            }
        }
        Ok(())
    }

    /// An accepted Docker start consumes its gates. Their observations remain
    /// in the action report, but a later outage cannot invalidate a running
    /// consumer unless one of its health edges also reaches that gate.
    pub(super) fn release_start_gates(&mut self) {
        let mut required = self.health.clone();
        let mut services: HashSet<String> = required.iter().map(|pr| pr.service.clone()).collect();
        if let Scope::Service(name) = self.scope {
            services.insert(name.into());
        }
        for (name, stage) in &self.services {
            if matches!(
                stage,
                Service::WaitingToStart { .. }
                    | Service::Starting {
                        acknowledged: false,
                        ..
                    }
            ) {
                let gates = self.state.config.services[name]
                    .start_after
                    .iter()
                    .map(|key| ProbeRef::parse(key).unwrap())
                    .collect();
                for pr in self.state.graph.health_closure(gates) {
                    services.insert(pr.service.clone());
                    required.insert(pr);
                }
            }
        }
        for (pr, check) in &mut self.checks {
            if *check == Check::Passed && !required.contains(pr) {
                *check = Check::Released;
            }
        }
        for (name, stage) in &mut self.services {
            if matches!(stage, Service::Running { .. }) && !services.contains(name) {
                *stage = Service::Released;
            }
        }
    }
}
