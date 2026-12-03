//! Control operations (converge, start, stop, restart, reprobe) and the
//! probe-state transitions, events and reasons they share.

mod apply;
pub mod converge;
mod emit;
mod lock;
mod reasons;
pub mod reprobe;
mod response;
pub mod restart;
#[cfg(test)]
mod scenarios;
pub mod start;
pub mod stop;
#[cfg(test)]
mod tests;

use apply::apply_probe_result;
pub use apply::{activate_target_transitive, mark_all_probes_red, propagate_all_pending};
use emit::target_states_locked;
pub use emit::{emit_propagated_changes, emit_svc_display_states, emit_target_states};
pub use lock::{OpGuard, OpLock};
pub use reasons::{compute_svc_detail, compute_svc_reason, compute_target_reasons, target_reason};
pub use response::{OpActions, OpResponse, ProbeStatus, TargetStatus};

use crate::api::AppState;
use crate::error::{GantryError, Result};
use crate::events::Event;

/// Report one operation as a single `op_start`/`op_complete` pair. Composite
/// operations such as restart run their steps unreported inside one report.
/// An error without a response completes as `failed`.
pub(crate) async fn report(
    state: &AppState,
    op: &str,
    name: &str,
    operation: impl Future<Output = Result<OpResponse>>,
) -> Result<OpResponse> {
    state.events.emit(Event::op_start(op, name));
    let start = std::time::Instant::now();
    let result = operation.await;
    let (outcome, duration_ms) = match &result {
        Ok(response) => (response.result.as_str(), response.duration_ms),
        Err(_) => ("failed", start.elapsed().as_millis() as u64),
    };
    state
        .events
        .emit(Event::op_complete(op, name, outcome, duration_ms));
    result
}

/// One deadline covers a whole request, including every step of a restart.
pub(crate) fn deadline_after(timeout: std::time::Duration) -> Result<tokio::time::Instant> {
    tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| GantryError::Validation("timeout is too large".into()))
}
