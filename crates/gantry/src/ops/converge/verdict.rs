//! The verdict: one coherent health snapshot for the reply after the request ends.

use super::*;

impl Request<'_> {
    pub(super) async fn finish(
        mut self,
        start: Instant,
        error: Option<String>,
        expired: bool,
    ) -> OpResponse {
        self.settle_checks(start, expired).await;
        crate::ops::emit_svc_display_states(self.state).await;
        let affected: Vec<_> = self.services.keys().map(String::as_str).collect();
        let mut failures = IndexSet::new();
        let mut not_green = IndexSet::new();
        let mut statuses = IndexMap::new();
        let targets;
        {
            // Hold one coherent health snapshot for the verdict, probe details,
            // and target states returned to the caller.
            let mut runtime = self.state.runtime.write().await;
            let RuntimeState {
                services,
                targets: current_targets,
            } = &mut *runtime;
            targets =
                crate::ops::target_states_locked(self.state, services, current_targets, &affected);
            for (name, stage) in &self.services {
                if let Some(why) = self.service_failure(name, stage, &services[name]) {
                    if let Service::Starting { .. } = stage {
                        // A start already sent cannot be recalled; Docker may finish it.
                        self.actions.start_errors.insert(name.clone(), why.clone());
                    }
                    not_green.insert(name.clone());
                    failures.insert(why);
                }
            }
            for (pr, check) in &self.checks {
                let svc = &services[&pr.service];
                let probe = &svc.probes[&pr.probe];
                let display = ProbeDisplayState::from_probe(probe, svc.state).as_str();
                let key = pr.to_string();
                let mut status = self
                    .statuses
                    .shift_remove(&key)
                    .unwrap_or_else(|| ProbeStatus::new(display, display, probe.state.reason()));
                if *check == Check::Released {
                    statuses.insert(key, status);
                    continue;
                }
                if status.state != display {
                    status.supersede(display, probe.state.reason());
                }
                if *check != Check::Passed || !probe.state.is_green() {
                    not_green.insert(pr.service.clone());
                    let why = self.check_failure(pr, check, svc, expired);
                    if matches!(check, Check::Waiting | Check::Checking(_))
                        && status.state == "green"
                    {
                        status.supersede("pending", Some("fresh check did not complete".into()));
                    }
                    if let Some(why) = why {
                        status.reason.get_or_insert(why.clone());
                        failures.insert(why);
                    }
                }
                statuses.insert(key, status);
            }
        }
        if let Scope::Target(name) = self.scope
            && targets
                .get(name)
                .is_some_and(|target| target.state != "green")
            && error.is_none()
            && failures.is_empty()
        {
            failures.insert(format!("target {name} is not green"));
        }
        let mut reasons = IndexSet::new();
        reasons.extend(error);
        reasons.extend(failures);
        let failed = !reasons.is_empty() || !not_green.is_empty();
        OpResponse {
            result: if failed { "failed" } else { "ok" }.into(),
            duration_ms: start.elapsed().as_millis() as u64,
            error: failed.then(|| reasons.into_iter().collect::<Vec<_>>().join("; ")),
            not_green: not_green.into_iter().collect(),
            actions: self.actions,
            probes: statuses,
            targets,
        }
    }

    /// An expired or interrupted request owns no active probes after its
    /// futures are dropped. Preserve completed observations and clear pulsing
    /// checks only if the same run still owns them.
    async fn settle_checks(&mut self, start: Instant, expired: bool) {
        for (pr, check) in &self.checks {
            if let Check::Checking(generation) = check {
                if expired {
                    let outcome = ProbeOutcome::immediate(ProbeResult::Failed {
                        error: format!("request timeout checking {pr}"),
                        duration_ms: start.elapsed().as_millis() as u64,
                    });
                    crate::ops::apply_probe_result(
                        self.state,
                        pr,
                        *generation,
                        &outcome,
                        &mut self.statuses,
                    )
                    .await;
                } else {
                    let mut runtime = self.state.runtime.write().await;
                    let services = &mut runtime.services;
                    let svc = &services[&pr.service];
                    if svc.state == ServiceState::Running
                        && svc.generation == *generation
                        && matches!(
                            svc.probes[&pr.probe].state,
                            ProbeState::Pending(PendingReason::Reprobing)
                        )
                    {
                        set_pending(
                            self.state,
                            services,
                            pr,
                            PendingReason::Unchecked,
                            &mut self.statuses,
                        );
                    }
                }
            }
        }
    }

    /// Why a required probe is not green, if the request can tell.
    fn check_failure(
        &self,
        pr: &ProbeRef,
        check: &Check,
        svc: &ServiceRuntime,
        expired: bool,
    ) -> Option<String> {
        let probe = &svc.probes[&pr.probe];
        match check {
            Check::Failed(why) => Some(format!("{pr}: {why}")),
            Check::Checking(_) if expired => Some(format!("timeout checking {pr}")),
            Check::Waiting if svc.state == ServiceState::Running => probe
                .depends_on
                .iter()
                .find(|dep| self.checks.get(*dep) != Some(&Check::Passed))
                .map(|dep| format!("{pr} waiting for {dep}")),
            Check::Passed => Some(format!(
                "{pr}: {}",
                probe
                    .state
                    .reason()
                    .unwrap_or_else(|| "health changed".into())
            )),
            _ => None,
        }
    }

    /// Why a selected service keeps the request from succeeding, if it does.
    fn service_failure(&self, name: &str, stage: &Service, svc: &ServiceRuntime) -> Option<String> {
        match stage {
            Service::Unavailable(why) => Some(why.clone()),
            Service::NotRunning(status) => {
                let detail = svc
                    .runtime_detail
                    .as_deref()
                    .map(|msg| format!(" ({msg})"))
                    .unwrap_or_default();
                Some(format!("service {name} is {status}{detail}"))
            }
            Service::Inspect => Some(format!("{name} was not inspected")),
            Service::WaitingToStart { .. } => {
                let gates: Vec<_> = svc
                    .start_after
                    .iter()
                    .filter(|dep| self.checks.get(*dep) != Some(&Check::Passed))
                    .map(ToString::to_string)
                    .collect();
                Some(format!(
                    "{name} waiting for start_after {}",
                    gates.join(", ")
                ))
            }
            Service::Starting { .. } => Some(format!(
                "start of {name} was not confirmed; Docker may still complete it"
            )),
            Service::Running { .. } if stage.run_changed(svc) => Some(changed_run(name, svc)),
            Service::Running { .. } if self.verifying.contains(name) => Some(format!(
                "current Docker run of {name} was not verified before completion"
            )),
            Service::Running { .. } | Service::Released => None,
        }
    }
}
