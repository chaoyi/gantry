//! The JSON reply of every control operation.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct OpResponse {
    pub result: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Services whose required start or health checks did not complete successfully.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_green: Vec<String>,
    pub actions: OpActions,
    pub probes: indexmap::IndexMap<String, ProbeStatus>,
    pub targets: indexmap::IndexMap<String, TargetStatus>,
}

impl OpResponse {
    pub fn ok(
        start_time: std::time::Instant,
        actions: OpActions,
        probes: indexmap::IndexMap<String, ProbeStatus>,
        targets: indexmap::IndexMap<String, TargetStatus>,
    ) -> Self {
        Self {
            result: "ok".to_string(),
            duration_ms: start_time.elapsed().as_millis() as u64,
            error: None,
            not_green: vec![],
            actions,
            probes,
            targets,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct OpActions {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub started: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restarted: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stopped: Vec<String>,
    #[serde(skip_serializing_if = "indexmap::IndexMap::is_empty")]
    pub start_errors: indexmap::IndexMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeStatus {
    pub state: String,
    pub prev: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logs: Option<Vec<String>>,
}

impl ProbeStatus {
    /// A state change without evidence from a check.
    pub fn new(state: &str, prev: &str, reason: Option<String>) -> Self {
        Self {
            state: state.into(),
            prev: prev.into(),
            reason,
            probe_ms: None,
            error: None,
            logs: None,
        }
    }

    /// Report a later state, dropping the evidence of the check it replaces.
    pub fn supersede(&mut self, state: &str, reason: Option<String>) {
        *self = Self::new(state, &self.prev, reason);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetStatus {
    pub state: String,
    pub prev: String,
}
