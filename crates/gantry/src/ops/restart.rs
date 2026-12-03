use std::sync::Arc;
use std::time::{Duration, Instant};

use super::converge::{Mode, Scope, run_request};
use crate::api::AppState;
use crate::error::{GantryError, Result};
use crate::ops::OpResponse;

/// Stop then start one service under one deadline, reported as one restart.
pub async fn restart(state: &Arc<AppState>, name: &str, timeout: Duration) -> Result<OpResponse> {
    if !state.config.services.contains_key(name) {
        return Err(GantryError::NotFound(format!("service '{name}' not found")));
    }
    let deadline = super::deadline_after(timeout)?;
    let restart = async {
        let start = Instant::now();
        tokio::time::timeout_at(deadline, super::stop::stop_service(state, name))
            .await
            .map_err(|_| GantryError::Timeout)??;
        let mut response = run_request(state, Scope::Service(name), Mode::Start, deadline).await;
        if response.actions.started.iter().any(|s| s == name) {
            response.actions.restarted.push(name.to_string());
            response.actions.started.retain(|s| s != name);
        }
        response.duration_ms = start.elapsed().as_millis() as u64;
        Ok(response)
    };
    super::report(state, "restart", name, restart).await
}
