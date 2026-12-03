use std::sync::Arc;
use std::time::Duration;

use super::converge::{Mode, Scope, operate};
use crate::api::AppState;
use crate::error::Result;
use crate::ops::OpResponse;

pub async fn reprobe_service(
    state: &Arc<AppState>,
    name: &str,
    timeout: Duration,
) -> Result<OpResponse> {
    operate(state, Scope::Service(name), Mode::Check, timeout).await
}

pub async fn reprobe_target(
    state: &Arc<AppState>,
    name: &str,
    timeout: Duration,
) -> Result<OpResponse> {
    operate(state, Scope::Target(name), Mode::Check, timeout).await
}

pub async fn reprobe_all(state: &Arc<AppState>, timeout: Duration) -> Result<OpResponse> {
    operate(state, Scope::Running, Mode::Check, timeout).await
}
