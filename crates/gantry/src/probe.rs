pub mod log;
pub mod tcp;

use std::time::Duration;

use crate::config::{BackoffConfig, DefaultsConfig, ProbeConfig};
use crate::docker::{ContainerRun, DockerClient};

#[derive(Debug, Clone)]
pub enum ProbeResult {
    Ok { duration_ms: u64 },
    Failed { error: String, duration_ms: u64 },
}

#[derive(Debug, Clone)]
pub struct ProbeAttempt {
    pub attempt: u32,
    pub ok: bool,
    /// Milliseconds elapsed since probe started (wall clock position of this attempt)
    pub elapsed_ms: u64,
    pub error: Option<String>,
    /// Human-readable probe detail, e.g. "tcp :5432" or "log \"ready to accept\""
    pub detail: String,
    /// Wall-clock timestamp when this attempt occurred
    pub ts: i64,
}

#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub result: ProbeResult,
    pub attempts: Vec<ProbeAttempt>,
    /// The log line that decided a log probe (for UI display).
    pub matched_line: Option<String>,
}

impl ProbeAttempt {
    pub fn new(
        attempt: u32,
        ok: bool,
        elapsed_ms: u64,
        error: Option<String>,
        detail: String,
    ) -> Self {
        Self {
            ts: chrono::Utc::now().timestamp_millis(),
            attempt,
            ok,
            elapsed_ms,
            error,
            detail,
        }
    }
}

impl ProbeOutcome {
    /// A result reached without a probe attempt to report.
    pub fn immediate(result: ProbeResult) -> Self {
        Self {
            result,
            attempts: Vec::new(),
            matched_line: None,
        }
    }

    /// One attempt that decided `result`.
    fn single(result: ProbeResult, detail: String, matched_line: Option<String>) -> Self {
        let (ok, ms, err) = match &result {
            ProbeResult::Ok { duration_ms } => (true, *duration_ms, None),
            ProbeResult::Failed { error, duration_ms } => {
                (false, *duration_ms, Some(error.clone()))
            }
        };
        Self {
            attempts: vec![ProbeAttempt::new(1, ok, ms, err, detail)],
            result,
            matched_line,
        }
    }
}

/// Check one probe of `service_name`'s current `run` within the request's
/// `remaining` time and the probe's own timeout. With `wait`, TCP retries
/// and a log probe waits for a new line; without it, one current
/// observation decides.
pub async fn run_probe(
    docker: &DockerClient,
    service_name: &str,
    run: &ContainerRun,
    config: &ProbeConfig,
    remaining: Duration,
    defaults: &DefaultsConfig,
    wait: bool,
) -> ProbeOutcome {
    let timeout = config.timeout(defaults).unwrap_or(remaining).min(remaining);
    match config {
        ProbeConfig::Tcp { host, port, .. } => {
            let host = host.as_deref().unwrap_or(service_name);
            if wait {
                tcp::probe_tcp(host, *port, timeout, &defaults.probe_backoff).await
            } else {
                tcp::probe_tcp_once(host, *port, timeout).await
            }
        }
        ProbeConfig::Log {
            success, failure, ..
        } => {
            let (result, matched) =
                log::probe_log(docker, run, success, failure.as_deref(), timeout, wait).await;
            let shown = &success[..success.floor_char_boundary(40)];
            ProbeOutcome::single(result, format!("log \"{shown}\""), matched)
        }
        ProbeConfig::Meta => ProbeOutcome::immediate(ProbeResult::Ok { duration_ms: 0 }),
    }
}

pub struct BackoffIter {
    current: Duration,
    max: Duration,
    multiplier: f64,
}

impl BackoffIter {
    pub fn new(config: &BackoffConfig) -> Self {
        Self {
            current: config.initial,
            max: config.max,
            multiplier: config.multiplier,
        }
    }
}

impl Iterator for BackoffIter {
    type Item = Duration;

    fn next(&mut self) -> Option<Duration> {
        let val = self.current;
        self.current = Duration::try_from_secs_f64(self.current.as_secs_f64() * self.multiplier)
            .unwrap_or(self.max)
            .min(self.max);
        Some(val)
    }
}
