pub mod log;
pub mod tcp;

use std::time::{Duration, Instant};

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
    /// Log lines that matched success/failure patterns (for UI display).
    pub matched_lines: Vec<String>,
    /// Service generation at probe dispatch time.
    /// Used to discard stale results when the service has been restarted.
    pub generation: u64,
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
    pub fn immediate(result: ProbeResult) -> Self {
        Self {
            result,
            attempts: Vec::new(),
            matched_lines: Vec::new(),
            generation: u64::MAX,
        }
    }

    /// Create a single-attempt outcome from a ProbeResult.
    pub fn single(result: ProbeResult, detail: &str) -> Self {
        let (ok, ms, err) = match &result {
            ProbeResult::Ok { duration_ms } => (true, *duration_ms, None),
            ProbeResult::Failed { error, duration_ms } => {
                (false, *duration_ms, Some(error.clone()))
            }
        };
        Self {
            attempts: vec![ProbeAttempt::new(1, ok, ms, err, detail.to_string())],
            result,
            matched_lines: Vec::new(),
            generation: u64::MAX,
        }
    }

    pub fn with_matched_lines(mut self, lines: Vec<String>) -> Self {
        self.matched_lines = lines;
        self
    }
}

/// Wait for readiness within the shared operation budget.
pub async fn run_with_retry(
    docker: &DockerClient,
    service_name: &str,
    run: &ContainerRun,
    config: &ProbeConfig,
    remaining: Duration,
    defaults: &DefaultsConfig,
) -> ProbeOutcome {
    run_probe(docker, service_name, run, config, remaining, defaults, true).await
}

/// Read one current observation without waiting for new log records or retrying TCP.
pub async fn run_single_attempt(
    docker: &DockerClient,
    service_name: &str,
    run: &ContainerRun,
    config: &ProbeConfig,
    remaining: Duration,
    defaults: &DefaultsConfig,
) -> ProbeOutcome {
    run_probe(
        docker,
        service_name,
        run,
        config,
        remaining,
        defaults,
        false,
    )
    .await
}

async fn run_probe(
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
                return tcp::probe_tcp(host, *port, timeout, &defaults.probe_backoff).await;
            }
            let start = Instant::now();
            let connect = tokio::net::TcpStream::connect((host, *port));
            let response = tokio::time::timeout(timeout.min(Duration::from_secs(5)), connect).await;
            let duration_ms = start.elapsed().as_millis() as u64;
            let result = match response {
                Ok(Ok(_)) => ProbeResult::Ok { duration_ms },
                Ok(Err(e)) => ProbeResult::Failed {
                    error: e.to_string(),
                    duration_ms,
                },
                Err(_) => ProbeResult::Failed {
                    error: "timeout".into(),
                    duration_ms,
                },
            };
            ProbeOutcome::single(result, &format!("tcp :{port}"))
        }
        ProbeConfig::Log {
            success, failure, ..
        } => {
            let (result, matched) =
                log::probe_log(docker, run, success, failure.as_deref(), timeout, wait).await;
            ProbeOutcome::single(result, &format!("log \"{}\"", truncate(success, 40)))
                .with_matched_lines(matched)
        }
        ProbeConfig::Meta => ProbeOutcome::immediate(ProbeResult::Ok { duration_ms: 0 }),
    }
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        // Find a char boundary at or before `max` to avoid panicking on multi-byte UTF-8
        let end = s.floor_char_boundary(max);
        &s[..end]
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
