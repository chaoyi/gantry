//! Operations driven end to end over the scripted container runtime: the
//! request state machine, real log probes, the event watcher and the
//! operation events, without Docker.

use std::time::Duration;

use crate::docker::fake::{FakeRuntime, Step};
use crate::events::Event;
use crate::model::{ProbeDisplayState, ProbeState, ServiceState};
use crate::ops::converge::converge;
use crate::ops::reprobe::{reprobe_all, reprobe_service, reprobe_target};
use crate::ops::restart::restart;
use crate::ops::stop::stop;
use crate::testing::{Scenario, eventually};

/// db starts after store and app after db and cache; app's health also
/// depends on db. Each process logs `ready` when its script says so.
const CHAIN: &str = r#"
defaults: {probe_backoff: {initial: 10ms, max: 50ms}}
services:
  store:
    container: store
    probes:
      ready: {probe: {type: log, success: '^ready$', failure: '^FATAL', timeout: 2s}}
  cache:
    container: cache
    probes:
      ready: {probe: {type: log, success: '^ready$', timeout: 2s}}
  db:
    container: db
    start_after: [store.ready]
    probes:
      ready: {probe: {type: log, success: '^ready$', failure: '^FATAL', timeout: 2s}}
  app:
    container: app
    start_after: [db.ready, cache.ready]
    probes:
      ready:
        probe: {type: log, success: '^ready$', timeout: 2s}
        depends_on: [db.ready]
targets:
  app: {probes: [app.ready]}
"#;

const SERVICES: [&str; 4] = ["store", "cache", "db", "app"];

const PATIENT: Duration = Duration::from_secs(5);

/// Every service logs `ready` as soon as it starts; `running` start first.
fn ready_at_start(docker: &FakeRuntime, running: &[&str]) {
    for name in SERVICES {
        docker.on_start(name, [Step::log("ready")]);
    }
    for name in running {
        docker.start(name);
    }
}

/// All four services running and green.
async fn converged() -> Scenario {
    let mut scenario = Scenario::new(CHAIN, |docker| ready_at_start(docker, &SERVICES)).await;
    let response = converge(&scenario.state, "app", PATIENT).await.unwrap();
    assert_eq!(response.result, "ok", "{response:?}");
    scenario.events();
    scenario
}

#[tokio::test]
async fn cold_converge_starts_in_start_after_order_and_independent_services_together() {
    let mut scenario = Scenario::new(CHAIN, |docker| {
        ready_at_start(docker, &[]);
        // Neither independent service becomes ready until both have started.
        docker.on_start("store", []);
        docker.on_start("cache", []);
    })
    .await;
    let state = scenario.state.clone();
    let converging = tokio::spawn(async move { converge(&state, "app", PATIENT).await });
    let docker = &scenario.docker;
    eventually("store and cache to start together", || {
        docker.started() == ["store", "cache"] || docker.started() == ["cache", "store"]
    })
    .await;
    docker.log("store", "ready");
    docker.log("cache", "ready");
    let response = converging.await.unwrap().unwrap();
    assert_eq!(response.result, "ok", "{response:?}");
    assert_eq!(response.targets["app"].state, "green");

    let started = &response.actions.started;
    let order = |name: &str| started.iter().position(|s| s == name).unwrap();
    assert_eq!(started.len(), 4, "{started:?}");
    assert!(order("store") < order("db") && order("db") < order("app"));
    assert!(order("cache") < order("app"));
    let calls = docker.calls();
    let start = |name: &str| calls.iter().find(|c| c.container == name).unwrap().at;
    let ready = |name: &str| docker.logged_at(name, "ready").unwrap();
    assert!(start("db") > ready("store"));
    assert!(start("app") > ready("db") && start("app") > ready("cache"));
    assert_eq!(
        scenario.ops(),
        ["start converge app", "complete converge app ok"]
    );
}

#[tokio::test]
async fn converge_reuses_running_services_and_checks_their_health_afresh() {
    let mut scenario = Scenario::new(CHAIN, |docker| ready_at_start(docker, &SERVICES)).await;
    let response = converge(&scenario.state, "app", PATIENT).await.unwrap();
    assert_eq!(response.result, "ok", "{response:?}");
    assert!(response.actions.started.is_empty());
    assert!(scenario.docker.started().is_empty());
    // A running app needs no start gates: only its health closure is checked.
    let checked: Vec<_> = response.probes.keys().collect();
    assert_eq!(checked, ["app.ready", "db.ready"]);
    for status in response.probes.values() {
        assert_eq!(status.state, "green");
        assert_eq!(status.logs.as_deref(), Some(&["ready".to_owned()][..]));
    }
    let results: Vec<_> = scenario
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::ProbeResult { probe, result, .. } => Some(format!("{probe} {result}")),
            _ => None,
        })
        .collect();
    assert_eq!(results, ["db.ready ok", "app.ready ok"]);

    // The latest matching line decides: a later failure line fails the check.
    scenario.docker.log("db", "FATAL: index corrupt");
    let response = converge(&scenario.state, "app", PATIENT).await.unwrap();
    assert_eq!(response.result, "failed");
    let error = response.error.unwrap();
    assert!(
        error.contains("db.ready: failure pattern matched"),
        "{error}"
    );
    let db = &response.probes["db.ready"];
    assert_eq!(db.state, "red");
    assert_eq!(
        db.logs.as_deref(),
        Some(&["FATAL: index corrupt".to_owned()][..])
    );
    assert_eq!(response.not_green, ["app", "db"]);
    assert!(scenario.docker.started().is_empty());
}

#[tokio::test]
async fn an_expired_deadline_fails_the_request_and_leaves_no_probe_probing() {
    let scenario = Scenario::new(CHAIN, |docker| {
        ready_at_start(docker, &[]);
        docker.on_start("app", []);
    })
    .await;
    let response = converge(&scenario.state, "app", Duration::from_millis(300))
        .await
        .unwrap();
    assert_eq!(response.result, "failed");
    let error = response.error.unwrap();
    assert!(error.contains("request timeout"), "{error}");
    assert!(error.contains("timeout checking app.ready"), "{error}");
    assert_eq!(response.probes["app.ready"].state, "red");
    assert!(response.probes.values().all(|p| p.state != "probing"));
    let runtime = scenario.state.runtime.read().await;
    for svc in runtime.services.values() {
        for probe in svc.probes.values() {
            let display = ProbeDisplayState::from_probe(probe, svc.state);
            assert!(
                !matches!(display, ProbeDisplayState::Probing),
                "{} is still probing",
                probe.probe_ref
            );
        }
    }
}

#[tokio::test]
async fn a_start_docker_confirms_after_the_deadline_is_reported_then_observed() {
    let scenario = Scenario::new(CHAIN, |docker| {
        ready_at_start(docker, &["store", "cache", "db"]);
        docker.delay_start("app", Duration::from_secs(1));
    })
    .await;
    let response = converge(&scenario.state, "app", Duration::from_millis(300))
        .await
        .unwrap();
    assert_eq!(response.result, "failed");
    assert!(response.actions.started.is_empty());
    assert_eq!(
        response.actions.start_errors["app"],
        "start of app was not confirmed; Docker may still complete it"
    );
    assert_eq!(
        scenario.state.runtime.read().await.services["app"].state,
        ServiceState::Stopped
    );
    // Docker finishes the start after the reply; the event watcher sees it.
    scenario
        .until("Docker to finish starting app", |runtime| {
            runtime.services["app"].state == ServiceState::Running
        })
        .await;
}

#[tokio::test]
async fn a_health_dependency_exiting_during_converge_fails_it_promptly() {
    let scenario = Scenario::new(CHAIN, |docker| {
        ready_at_start(docker, &["store", "cache", "db"]);
        docker.on_start("app", []);
    })
    .await;
    let state = scenario.state.clone();
    let converging = tokio::spawn(async move { converge(&state, "app", PATIENT).await });
    scenario
        .until("app to start", |runtime| {
            runtime.services["app"].state == ServiceState::Running
        })
        .await;
    let exited = std::time::Instant::now();
    scenario.docker.exit("db", 1);
    let response = converging.await.unwrap().unwrap();
    assert!(exited.elapsed() < Duration::from_secs(1));
    assert_eq!(response.result, "failed");
    let error = response.error.unwrap();
    assert!(
        error.contains("service db exited or changed Docker run during the request"),
        "{error}"
    );
    assert!(error.contains("container exited with code 1"), "{error}");
}

#[tokio::test]
async fn a_client_disconnecting_mid_request_does_not_cancel_the_operation() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let mut scenario = Scenario::new(CHAIN, |docker| {
        ready_at_start(docker, &["store", "cache", "db"]);
        docker.on_start("app", []);
    })
    .await;
    let router = crate::api::routes::router(scenario.state.clone());
    let request = Request::post("/api/converge/target/app?timeout=5")
        .body(Body::empty())
        .unwrap();
    let client = tokio::spawn(router.oneshot(request));
    scenario
        .until("app to start", |runtime| {
            runtime.services["app"].state == ServiceState::Running
        })
        .await;
    // Hyper drops the handler's future when its client goes away.
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());
    scenario.docker.log("app", "ready");

    let lock = scenario.state.op_lock.clone();
    eventually("the operation to finish", || lock.current_op().is_none()).await;
    assert_eq!(
        scenario.ops(),
        ["start converge app", "complete converge app ok"]
    );
    let runtime = scenario.state.runtime.read().await;
    assert!(matches!(runtime.probe("app.ready"), ProbeState::Green));
    for svc in runtime.services.values() {
        for probe in svc.probes.values() {
            let display = ProbeDisplayState::from_probe(probe, svc.state);
            let probing = matches!(display, ProbeDisplayState::Probing);
            assert!(!probing, "{} is still probing", probe.probe_ref);
        }
    }
}

#[tokio::test]
async fn reprobe_never_starts_a_container_and_all_checks_only_running_services() {
    let mut scenario = Scenario::new(CHAIN, |docker| {
        ready_at_start(docker, &["store", "cache", "db"]);
    })
    .await;
    let service = reprobe_service(&scenario.state, "app", PATIENT)
        .await
        .unwrap();
    let target = reprobe_target(&scenario.state, "app", PATIENT)
        .await
        .unwrap();
    for response in [service, target] {
        assert_eq!(response.result, "failed");
        assert_eq!(response.error.as_deref(), Some("service app is stopped"));
    }

    let all = reprobe_all(&scenario.state, PATIENT).await.unwrap();
    assert_eq!(all.result, "ok", "{all:?}");
    let checked: Vec<_> = all.probes.keys().collect();
    assert_eq!(checked, ["store.ready", "cache.ready", "db.ready"]);
    assert!(all.probes.values().all(|p| p.state == "green"));
    assert!(scenario.docker.started().is_empty());
    assert_eq!(
        scenario.ops(),
        [
            "start reprobe app",
            "complete reprobe app failed",
            "start reprobe app",
            "complete reprobe app failed",
            "start reprobe all",
            "complete reprobe all ok",
        ]
    );
}

#[tokio::test]
async fn stop_cascades_red_to_health_dependents_and_reports_stopped_probes() {
    let mut scenario = converged().await;
    let response = stop(&scenario.state, "db").await.unwrap();
    assert_eq!(response.result, "ok");
    assert_eq!(response.actions.stopped, ["db"]);
    assert_eq!(response.probes["db.ready"].state, "stopped");
    let app = &response.probes["app.ready"];
    assert_eq!((app.state.as_str(), app.prev.as_str()), ("red", "green"));
    assert_eq!(app.reason.as_deref(), Some("dep red: db.ready"));
    assert_eq!(response.targets["app"].state, "red");
    let calls = scenario.docker.calls();
    let last = calls.last().unwrap();
    assert_eq!((last.action, last.container.as_str()), ("stop", "db"));

    let events: Vec<_> = scenario
        .events()
        .into_iter()
        .map(|event| event.to_ws_event())
        .collect();
    let stopped = events
        .iter()
        .find(|e| e.entity == "db.ready" && e.data["display_state"] == "stopped")
        .expect("db.ready is published as stopped");
    assert_eq!(stopped.level, "debug");
    let crashed: Vec<_> = events
        .iter()
        .filter(|e| e.category == "service" && e.data["state"] == "crashed")
        .collect();
    assert!(
        crashed.is_empty(),
        "a requested stop is not a crash: {crashed:?}"
    );
    let ops: Vec<_> = events.iter().filter(|e| e.category == "op").collect();
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0].summary, "stop [db]");
    assert_eq!(ops[1].data["result"], "ok");
}

#[tokio::test]
async fn restart_begins_a_new_run_and_is_reported_once() {
    let mut scenario = converged().await;
    let before = scenario.docker.run("db").unwrap();
    let response = restart(&scenario.state, "db", PATIENT).await.unwrap();
    assert_eq!(response.result, "ok", "{response:?}");
    assert_eq!(response.actions.restarted, ["db"]);
    assert!(response.actions.started.is_empty());
    let after = scenario.docker.run("db").unwrap();
    assert_eq!(after.id, before.id);
    assert!(after.started_at > before.started_at);
    let calls: Vec<_> = scenario
        .docker
        .calls()
        .into_iter()
        .map(|call| format!("{} {}", call.action, call.container))
        .collect();
    assert_eq!(calls, ["stop db", "start db"]);
    assert_eq!(
        scenario.ops(),
        ["start restart db", "complete restart db ok"]
    );

    scenario.docker.fail_start("db", "no space left on device");
    let failed = restart(&scenario.state, "db", PATIENT).await.unwrap();
    assert_eq!(failed.result, "failed");
    assert_eq!(
        failed.actions.start_errors["db"],
        "docker error: no space left on device"
    );
    assert_eq!(
        scenario.ops(),
        ["start restart db", "complete restart db failed"]
    );
}
