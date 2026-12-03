use super::*;
use std::sync::Arc;

/// db starts after store.up and app after db.gate; other's health depends
/// on db.gate.
const GATES: &str = r#"
services:
  store:
    container: store
    probes:
      up: {probe: {type: meta}}
  db:
    container: db
    start_after: [store.up]
    probes:
      gate: {probe: {type: meta}, readiness: false}
      slow: {probe: {type: meta}}
  app:
    container: app
    start_after: [db.gate]
    probes:
      ready: {probe: {type: meta}}
  other:
    container: other
    probes:
      ready: {probe: {type: meta}, depends_on: [db.gate]}
targets:
  app: {probes: [app.ready]}
  db-and-app: {probes: [app.ready, db.slow]}
  gate-only: {probes: [db.gate]}
  other: {probes: [other.ready]}
"#;

fn test_state() -> Arc<AppState> {
    crate::testing::app_state(GATES)
}

fn request<'a>(state: &'a Arc<AppState>, target: &'a str, mode: Mode) -> Request<'a> {
    let mut request = Request::new(
        state,
        Scope::Target(target),
        mode,
        Deadline::now() + Duration::from_secs(8),
    );
    request.add_health_checks(state.graph.flatten_target(target, &state.config));
    request
}

async fn observe_running(request: &mut Request<'_>, name: &str) {
    let run = ContainerRun {
        id: format!("{name}-id"),
        started_at: chrono::Utc::now(),
    };
    let mut runtime = request.state.runtime.write().await;
    let svc = &mut runtime.services[name];
    svc.state = ServiceState::Running;
    svc.generation = 3;
    svc.run = Some(run.clone());
    request.record_entry(
        name.into(),
        Ok((ServiceState::Running, Some(run), 3)),
        svc.container_id(),
    );
}

fn observe_stopped(request: &mut Request<'_>, name: &str) {
    request.record_entry(
        name.into(),
        Ok((ServiceState::Stopped, None, 0)),
        Some(name),
    );
}

fn pass(generation: u64) -> ProbeOutcome {
    let mut result = ProbeOutcome::immediate(ProbeResult::Ok { duration_ms: 1 });
    result.generation = generation;
    result
}

#[tokio::test]
async fn target_only_probe_needs_an_explicit_target_or_dependency() {
    let state = test_state();
    let gate = ProbeRef::new("db", "gate");
    for mode in [Mode::Start, Mode::Check] {
        let mut db = Request::new(&state, Scope::Service("db"), mode, Deadline::now());
        db.select_service("db");
        observe_running(&mut db, "db").await;
        assert!(db.checks.contains_key(&ProbeRef::new("db", "slow")));
        assert!(!db.checks.contains_key(&gate));
    }
    let mut all = Request::new(&state, Scope::Running, Mode::Check, Deadline::now());
    observe_running(&mut all, "db").await;
    assert!(!all.checks.contains_key(&gate));
    observe_running(&mut all, "other").await;
    assert!(
        all.checks.contains_key(&gate),
        "other.ready requires db.gate"
    );
    assert!(
        request(&state, "gate-only", Mode::Check)
            .checks
            .contains_key(&gate)
    );
}

#[tokio::test]
async fn start_only_gates_expand_recursively_only_for_cold_services() {
    let state = test_state();
    let mut cold = request(&state, "app", Mode::Start);
    observe_stopped(&mut cold, "app");
    assert!(cold.checks.contains_key(&ProbeRef::new("db", "gate")));
    assert!(!cold.checks.contains_key(&ProbeRef::new("db", "slow")));
    observe_stopped(&mut cold, "db");
    assert!(cold.checks.contains_key(&ProbeRef::new("store", "up")));

    let mut warm = request(&state, "app", Mode::Start);
    observe_running(&mut warm, "app").await;
    assert_eq!(warm.checks.len(), 1);
    assert!(!warm.services.contains_key("db"));

    let mut check = request(&state, "app", Mode::Check);
    observe_stopped(&mut check, "app");
    assert_eq!(check.checks.len(), 1);
    assert!(matches!(
        check.services["app"],
        Service::NotRunning(ServiceState::Stopped)
    ));
    assert!(!check.services.contains_key("db"));
}

#[tokio::test]
async fn start_uses_the_required_fresh_gate_while_an_independent_check_is_pending() {
    let state = test_state();
    let mut request = request(&state, "db-and-app", Mode::Start);
    observe_stopped(&mut request, "app");
    observe_running(&mut request, "db").await;
    let gate = ProbeRef::new("db", "gate");
    let slow = ProbeRef::new("db", "slow");
    // The cached green must not release app.
    state.runtime.write().await.services["db"].probes["gate"].state = ProbeState::Green;
    let mut tasks = Tasks::new();
    request.dispatch(&mut tasks).await;
    assert!(matches!(
        request.services["app"],
        Service::WaitingToStart { .. }
    ));
    assert!(matches!(request.checks[&gate], Check::Checking(3)));
    assert!(matches!(request.checks[&slow], Check::Checking(3)));

    request
        .complete(Completion::Checked(gate.clone(), Ok(pass(3))), &mut tasks)
        .await
        .unwrap();
    request.dispatch(&mut tasks).await;
    assert!(matches!(request.services["app"], Service::Starting { .. }));
    assert!(matches!(request.checks[&slow], Check::Checking(3)));
    let scheduled = tasks.len();
    request.dispatch(&mut tasks).await;
    assert_eq!(tasks.len(), scheduled, "each start/check is scheduled once");
}

#[tokio::test]
async fn successful_scoped_refresh_preserves_health_of_an_overlapping_target() {
    let state = test_state();
    let mut request = request(&state, "gate-only", Mode::Check);
    observe_running(&mut request, "db").await;
    let gate = ProbeRef::new("db", "gate");
    {
        let mut runtime = state.runtime.write().await;
        let services = &mut runtime.services;
        services["other"].state = ServiceState::Running;
        services["db"].probes["gate"].state = ProbeState::Green;
        services["other"].probes["ready"].state = ProbeState::Green;
    }
    // Reprobe only the gate, which is also used by the other target.
    let mut tasks = Tasks::new();
    request.dispatch(&mut tasks).await;
    assert!(
        state.runtime.read().await.services["other"].probes["ready"]
            .state
            .is_green()
    );
    request
        .complete(Completion::Checked(gate, Ok(pass(3))), &mut tasks)
        .await
        .unwrap();
    assert!(
        state.runtime.read().await.services["other"].probes["ready"]
            .state
            .is_green()
    );
    assert!(!request.statuses.contains_key("other.ready"));
}

#[tokio::test]
async fn definitive_failure_finishes_despite_an_independent_running_check() {
    let state = test_state();
    let mut request = request(&state, "db-and-app", Mode::Start);
    observe_stopped(&mut request, "app");
    observe_running(&mut request, "db").await;
    let mut tasks = Tasks::new();
    request.dispatch(&mut tasks).await;
    let gate = ProbeRef::new("db", "gate");
    let mut failure = ProbeOutcome::immediate(ProbeResult::Failed {
        error: "upstream refused connection".into(),
        duration_ms: 1,
    });
    failure.generation = 3;
    let error = request
        .complete(Completion::Checked(gate, Ok(failure)), &mut tasks)
        .await
        .unwrap_err();
    assert!(error.contains("db.gate") && error.contains("upstream refused connection"));
    assert!(matches!(
        request.checks[&ProbeRef::new("db", "slow")],
        Check::Checking(_)
    ));
    drop(tasks);
    let response = request.finish(Instant::now(), Some(error), false).await;
    assert_eq!(response.result, "failed");
    assert_eq!(response.probes["db.slow"].state, "pending");
    assert!(
        response
            .error
            .unwrap()
            .contains("app waiting for start_after db.gate")
    );
    assert!(response.actions.started.is_empty());
}

#[tokio::test]
async fn observed_replacement_is_terminal_for_this_request() {
    let state = test_state();
    let mut request = request(&state, "app", Mode::Start);
    observe_running(&mut request, "app").await;
    {
        let mut runtime = state.runtime.write().await;
        let services = &mut runtime.services;
        services["app"].generation += 1;
    }
    let error = request.validate_runs().await.unwrap_err();
    assert!(error.contains("app") && error.contains("changed Docker run"));
    assert!(matches!(request.services["app"], Service::Unavailable(_)));
}
#[tokio::test]
async fn consumed_gate_can_exit_while_consumer_warms() {
    let state = test_state();
    let mut request = request(&state, "app", Mode::Start);
    observe_stopped(&mut request, "app");
    observe_running(&mut request, "db").await;
    let gate = ProbeRef::new("db", "gate");
    let mut tasks = Tasks::new();
    request.dispatch(&mut tasks).await;
    request
        .complete(Completion::Checked(gate.clone(), Ok(pass(3))), &mut tasks)
        .await
        .unwrap();
    request.dispatch(&mut tasks).await;
    request
        .complete(Completion::Started("app".into(), Ok(())), &mut tasks)
        .await
        .unwrap();
    assert!(matches!(request.checks[&gate], Check::Released));
    {
        let mut runtime = state.runtime.write().await;
        let services = &mut runtime.services;
        services["db"].state = ServiceState::Crashed;
        services["db"].generation += 1;
    }
    request.validate_runs().await.unwrap();
}

#[tokio::test]
async fn confirmed_start_requires_the_original_container_id() {
    let state = test_state();
    let mut request = request(&state, "app", Mode::Start);
    request.services.insert(
        "app".into(),
        Service::Starting {
            generation: 4,
            container_id: "original".into(),
            acknowledged: true,
            issued_at: chrono::Utc::now(),
        },
    );
    let replacement = ContainerRun {
        id: "replacement".into(),
        started_at: chrono::Utc::now(),
    };
    let mut tasks = Tasks::new();
    let error = request
        .complete(
            Completion::InspectedStart(
                "app".into(),
                Ok((ServiceState::Running, Some(replacement), 5)),
            ),
            &mut tasks,
        )
        .await
        .unwrap_err();
    assert!(error.contains("app") && error.contains("changed Docker run"));
}

#[tokio::test]
async fn failed_postcheck_inspection_clears_active_check() {
    let state = test_state();
    let mut request = request(&state, "gate-only", Mode::Check);
    observe_running(&mut request, "db").await;
    let gate = ProbeRef::new("db", "gate");
    let mut tasks = Tasks::new();
    request.dispatch(&mut tasks).await;
    request
        .complete(
            Completion::Checked(gate, Err(GantryError::Docker("offline".into()))),
            &mut tasks,
        )
        .await
        .unwrap_err();
    let runtime = state.runtime.read().await;
    let services = &runtime.services;
    assert!(services["db"].probes["gate"].state.is_probe_failed());
    assert!(
        services["db"].probes["gate"]
            .last_error
            .as_deref()
            .unwrap()
            .contains("offline")
    );
}

#[tokio::test]
async fn an_exit_on_either_side_of_admission_is_distinguished() {
    let state = test_state();
    let mut runtime = state.runtime.write().await;
    let svc = &mut runtime.services["app"];
    let admitted = chrono::Utc::now();
    svc.generation = 8;
    let observed = (ServiceState::Crashed, None, 8);
    let entry = (ServiceState::Running, 7);
    svc.finished_at = Some(admitted - chrono::Duration::nanoseconds(1));
    assert!(!changed_at_entry(entry, svc, &observed, admitted));
    svc.finished_at = Some(admitted + chrono::Duration::nanoseconds(1));
    assert!(changed_at_entry(entry, svc, &observed, admitted));
    svc.finished_at = None;
    assert!(changed_at_entry(entry, svc, &observed, admitted));
}
#[tokio::test]
async fn collapsed_same_id_restart_after_our_start_is_rejected() {
    let state = test_state();
    let mut runtime = state.runtime.write().await;
    let svc = &mut runtime.services["app"];
    let issued = chrono::Utc::now();
    svc.state = ServiceState::Running;
    svc.generation = 7;
    svc.run = Some(ContainerRun {
        id: "same-id".into(),
        started_at: issued + chrono::Duration::seconds(1),
    });
    svc.finished_at = Some(issued - chrono::Duration::nanoseconds(1));
    assert!(confirms_start(svc, 6, "same-id", issued));
    svc.finished_at = Some(issued + chrono::Duration::nanoseconds(1));
    assert!(!confirms_start(svc, 6, "same-id", issued));
}
#[tokio::test]
async fn explicit_start_launches_before_checking_ungated_health_dependencies() {
    let state = test_state();
    let mut request = Request::new(
        &state,
        Scope::Service("other"),
        Mode::Start,
        Deadline::now() + Duration::from_secs(8),
    );
    request.select_service("other");
    observe_stopped(&mut request, "other");
    let mut tasks = Tasks::new();
    request.dispatch(&mut tasks).await;
    assert!(matches!(
        request.services["other"],
        Service::Starting { .. }
    ));
    assert!(!request.services.contains_key("db"));

    request
        .complete(Completion::Started("other".into(), Ok(())), &mut tasks)
        .await
        .unwrap();
    let run = ContainerRun {
        id: "other".into(),
        started_at: chrono::Utc::now(),
    };
    {
        let mut runtime = state.runtime.write().await;
        let services = &mut runtime.services;
        services["other"].state = ServiceState::Running;
        services["other"].generation = 1;
        services["other"].run = Some(run.clone());
    }
    request
        .complete(
            Completion::InspectedStart("other".into(), Ok((ServiceState::Running, Some(run), 1))),
            &mut tasks,
        )
        .await
        .unwrap();
    assert!(matches!(request.services["db"], Service::Inspect));
    observe_stopped(&mut request, "db");
    let why = request.unavailable_reason();
    let response = request.finish(Instant::now(), why, false).await;
    assert_eq!(response.result, "failed");
    assert_eq!(response.actions.started, ["other"]);
    assert!(response.error.unwrap().contains("service db is stopped"));
}
