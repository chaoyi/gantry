use std::sync::Arc;
use std::time::Duration;

use super::converge::{Mode, Scope, operate};
use crate::api::AppState;
use crate::error::Result;
use crate::ops::OpResponse;

/// Start this service only. Its startup gates and health prerequisites can be
/// checked on running services. A target start can also start dependencies.
pub async fn start(state: &Arc<AppState>, name: &str, timeout: Duration) -> Result<OpResponse> {
    operate(state, Scope::Service(name), Mode::Start, timeout).await
}
