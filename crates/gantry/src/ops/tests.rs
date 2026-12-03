use std::sync::Arc;

use super::*;
use crate::api::AppState;
use crate::model::{PendingReason, ProbeRef, ProbeState, RedReason, ServiceState};
use crate::probe::{ProbeOutcome, ProbeResult};
use crate::testing::{DB_APP, failed};

/// An engine over [`DB_APP`] with its target activated.
fn app_state() -> Arc<AppState> {
    let state = crate::testing::app_state(DB_APP);
    state.runtime.try_write().unwrap().activate_targets();
    state
}

/// The same engine with every service running and every probe green.
async fn green() -> Arc<AppState> {
    let state = app_state();
    state.runtime.write().await.all_green();
    state
}

/// A result of the services' first observed runs.
fn outcome(result: ProbeResult) -> ProbeOutcome {
    let mut outcome = ProbeOutcome::immediate(result);
    outcome.generation = 0;
    outcome
}

/// Apply a check of `key` and report whether it was accepted.
async fn apply(state: &AppState, key: &str, outcome: &ProbeOutcome) -> bool {
    let pr = ProbeRef::parse(key).unwrap();
    apply_probe_result(state, &pr, outcome, &mut indexmap::IndexMap::new()).await
}

// ── apply_probe_result tests ──

#[tokio::test]
async fn apply_probe_ok_all_deps_green() {
    let state = green().await;

    // Mark app.http pending, but db.ready is green
    let reprobing = ProbeState::Pending(PendingReason::Reprobing);
    state.runtime.write().await.set("app.http", reprobing);

    apply(
        &state,
        "app.http",
        &outcome(ProbeResult::Ok { duration_ms: 5 }),
    )
    .await;

    assert!(state.runtime.read().await.probe("app.http").is_green());
}

#[tokio::test]
async fn apply_probe_ok_dep_red() {
    let state = green().await;

    // db.ready is red, app.http probe passes
    {
        let mut runtime = state.runtime.write().await;
        runtime.set("db.ready", failed("timeout"));
        runtime.set("app.http", ProbeState::Pending(PendingReason::Reprobing));
    }

    apply(
        &state,
        "app.http",
        &outcome(ProbeResult::Ok { duration_ms: 5 }),
    )
    .await;

    // Probe passed but dep is red → stays Red(DepRed)
    let runtime = state.runtime.read().await;
    assert!(
        runtime.probe("app.http").is_red(),
        "probe should be red when dep is red, got {:?}",
        runtime.probe("app.http")
    );
}

#[tokio::test]
async fn apply_probe_ok_dep_pending() {
    let state = green().await;

    // db.ready is pending, app.http probe passes
    {
        let mut runtime = state.runtime.write().await;
        runtime.set("db.ready", ProbeState::Pending(PendingReason::Reprobing));
        runtime.set("app.http", ProbeState::Pending(PendingReason::Reprobing));
    }

    apply(
        &state,
        "app.http",
        &outcome(ProbeResult::Ok { duration_ms: 5 }),
    )
    .await;

    // Probe passed but dep is pending → stays Pending(DepNotReady)
    let runtime = state.runtime.read().await;
    assert!(
        runtime.probe("app.http").is_pending(),
        "probe should be pending when dep is pending, got {:?}",
        runtime.probe("app.http")
    );
}

#[tokio::test]
async fn apply_probe_failed() {
    let state = green().await;

    let failure = outcome(ProbeResult::Failed {
        error: "connection refused".into(),
        duration_ms: 100,
    });
    apply(&state, "app.http", &failure).await;

    assert!(state.runtime.read().await.probe("app.http").is_red());
}

#[tokio::test]
async fn reject_previous_generation_and_stopped_results() {
    let state = green().await;
    let pr = ProbeRef::new("app", "http");
    let mut statuses = indexmap::IndexMap::new();
    let mut outcome = ProbeOutcome::immediate(ProbeResult::Ok { duration_ms: 1 });
    outcome.generation = 3;
    {
        let mut runtime = state.runtime.write().await;
        runtime.services["app"].generation = 4;
        runtime.set("app.http", ProbeState::Red(RedReason::ContainerDied));
    }
    assert!(!apply_probe_result(&state, &pr, &outcome, &mut statuses).await);
    state.runtime.write().await.services["app"].state = ServiceState::Stopped;
    outcome.generation = 4;
    assert!(!apply_probe_result(&state, &pr, &outcome, &mut statuses).await);
    assert!(statuses.is_empty());
    assert!(state.runtime.read().await.probe("app.http").is_red());
}

#[tokio::test]
async fn passing_checks_in_dependency_order_turn_every_probe_green() {
    let state = app_state();
    {
        let mut runtime = state.runtime.write().await;
        runtime.all_running();
        for svc in runtime.services.values_mut() {
            for probe in svc.probes.values_mut() {
                probe.state = ProbeState::Pending(PendingReason::Reprobing);
            }
        }
    }
    for key in state.graph.probe_topo_order().to_vec() {
        assert!(
            apply(&state, &key, &outcome(ProbeResult::Ok { duration_ms: 1 })).await,
            "{key} should pass once its dependencies have"
        );
    }
    let runtime = state.runtime.read().await;
    for svc in runtime.services.values() {
        assert!(svc.probes.values().all(|p| p.state.is_green()));
    }
}

#[tokio::test]
async fn stopping_a_service_publishes_its_stopped_probes() {
    let state = green().await;
    let mut events = state.events.subscribe();
    {
        let mut runtime = state.runtime.write().await;
        let db = &mut runtime.services["db"];
        db.state = ServiceState::Stopped;
        let changes = mark_all_probes_red("db", db, || RedReason::Stopped);
        emit_propagated_changes(&state, &runtime.services, &changes, &mut Default::default());
    }
    let mut stopped = Vec::new();
    while let Ok(event) = events.try_recv() {
        let ws = event.to_ws_event();
        if ws.category == "probe_state" && ws.data["display_state"] == "stopped" {
            assert_eq!(ws.level, "debug", "{}", ws.summary);
            stopped.push(ws.entity);
        }
    }
    assert_eq!(stopped, ["db.port", "db.ready"]);
}

#[tokio::test]
async fn a_reported_operation_emits_one_start_and_one_completion() {
    let state = app_state();
    let mut events = state.events.subscribe();
    let failed = report(&state, "restart", "db", async {
        Err(GantryError::Operation("boom".into()))
    })
    .await;
    assert!(failed.is_err());
    let ops: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| event.to_ws_event().data)
        .collect();
    assert_eq!(ops.len(), 2, "{ops:?}");
    assert_eq!(ops[0]["op"], "restart");
    assert!(ops[0].get("result").is_none());
    assert_eq!(ops[1]["op"], "restart");
    assert_eq!(ops[1]["result"], "failed");
}

// ── mark_pending_and_propagate test ──

#[tokio::test]
async fn mark_pending_propagates_downstream() {
    let state = green().await;

    // Mark db.ready pending → app.http (depends on db.ready) should go pending too
    let mut statuses = indexmap::IndexMap::new();
    {
        let mut runtime = state.runtime.write().await;
        let pending = ProbeState::Pending(PendingReason::Reprobing);
        runtime.set("db.ready", pending.clone());
        let mut changes = vec![(ProbeRef::new("db", "ready"), pending, ProbeState::Green)];
        state
            .graph
            .propagate_pending("db.ready", &mut runtime.services, &mut changes);
        emit_propagated_changes(&state, &runtime.services, &changes, &mut statuses);
    }

    let runtime = state.runtime.read().await;
    assert!(
        runtime.probe("app.http").is_pending(),
        "app.http should be pending after db.ready went pending, got {:?}",
        runtime.probe("app.http")
    );
}
