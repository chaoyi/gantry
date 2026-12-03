use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use crate::config::BackoffConfig;

use super::{BackoffIter, ProbeAttempt, ProbeOutcome, ProbeResult};

/// A backoff wait that would reach the deadline ends this long before it,
/// so the last attempt is made instead of slept through.
const LAST_ATTEMPT: Duration = Duration::from_millis(200);

pub async fn probe_tcp(
    host: &str,
    port: u16,
    deadline: Duration,
    backoff: &BackoffConfig,
) -> ProbeOutcome {
    let start = Instant::now();
    let addr = format!("{host}:{port}");
    let detail = format!("tcp :{port}");
    let mut attempt = 0u32;
    let mut attempts = Vec::new();
    let mut last = false;

    for wait in BackoffIter::new(backoff) {
        let remaining = deadline.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        attempt += 1;

        let elapsed_at_attempt = start.elapsed().as_millis() as u64;
        let connect_timeout = remaining.min(Duration::from_secs(2));
        match timeout(connect_timeout, TcpStream::connect(&addr)).await {
            Ok(Ok(_stream)) => {
                let total_ms = start.elapsed().as_millis() as u64;
                attempts.push(ProbeAttempt::new(
                    attempt,
                    true,
                    total_ms,
                    None,
                    detail.clone(),
                ));
                return ProbeOutcome {
                    result: ProbeResult::Ok {
                        duration_ms: total_ms,
                    },
                    attempts,
                    matched_lines: Vec::new(),
                    generation: 0,
                };
            }
            Ok(Err(e)) => {
                attempts.push(ProbeAttempt::new(
                    attempt,
                    false,
                    elapsed_at_attempt,
                    Some(e.to_string()),
                    detail.clone(),
                ));
            }
            Err(_) => {
                attempts.push(ProbeAttempt::new(
                    attempt,
                    false,
                    elapsed_at_attempt,
                    Some("timeout".into()),
                    detail.clone(),
                ));
            }
        }

        let remaining = deadline.saturating_sub(start.elapsed());
        if last || remaining.is_zero() {
            break;
        }
        last = wait >= remaining;
        sleep(if last {
            remaining.saturating_sub(LAST_ATTEMPT)
        } else {
            wait
        })
        .await;
    }

    let elapsed = start.elapsed().as_millis() as u64;
    ProbeOutcome {
        result: ProbeResult::Failed {
            error: format!("tcp :{port} timed out after {attempt} attempts"),
            duration_ms: elapsed,
        },
        attempts,
        matched_lines: Vec::new(),
        generation: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backoff(ms: u64) -> BackoffConfig {
        BackoffConfig {
            initial: Duration::from_millis(ms),
            max: Duration::from_millis(ms),
            multiplier: 2.0,
        }
    }

    /// A port that refuses connections until something listens on it.
    async fn closed_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn a_port_opening_during_the_last_wait_is_found_before_the_deadline() {
        let port = closed_port().await;
        // Attempts at 0 and 600 ms; the next wait would pass the 1 s deadline.
        let opening = tokio::spawn(async move {
            sleep(Duration::from_millis(700)).await;
            tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap()
        });
        let outcome = probe_tcp("127.0.0.1", port, Duration::from_secs(1), &backoff(600)).await;
        let _listener = opening.await.unwrap();
        assert!(
            matches!(outcome.result, ProbeResult::Ok { duration_ms } if duration_ms < 1000),
            "{:?}",
            outcome.result
        );
        assert_eq!(outcome.attempts.len(), 3);
    }

    #[tokio::test]
    async fn a_closed_port_fails_after_the_attempts_actually_made() {
        let port = closed_port().await;
        let started = Instant::now();
        let outcome = probe_tcp("127.0.0.1", port, Duration::from_secs(1), &backoff(600)).await;
        assert!(started.elapsed() < Duration::from_secs(1));
        let ProbeResult::Failed { error, .. } = &outcome.result else {
            panic!("{:?}", outcome.result);
        };
        assert_eq!(error, &format!("tcp :{port} timed out after 3 attempts"));
        assert_eq!(outcome.attempts.len(), 3);
    }
}
