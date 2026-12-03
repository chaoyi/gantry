use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::StreamExt;
use regex::Regex;

use super::ProbeResult;
use crate::docker::{ContainerRun, DockerClient};

struct Patterns {
    success: Regex,
    failure: Option<Regex>,
}

pub(crate) fn validate_patterns(success: &str, failure: Option<&str>) -> Result<(), String> {
    Patterns::new(success, failure).map(|_| ())
}

#[derive(Clone, Copy)]
pub(crate) enum LogWatch<'a> {
    Failures { contains: Option<&'a str> },
    Expect { contains: Option<&'a str> },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LogEvent {
    Success {
        line: String,
        timestamp: DateTime<Utc>,
    },
    Failure {
        line: String,
        timestamp: DateTime<Utc>,
    },
}

enum Selection<'a> {
    Latest,
    First(LogWatch<'a>),
}

impl Patterns {
    fn new(success: &str, failure: Option<&str>) -> Result<Self, String> {
        Ok(Self {
            success: Regex::new(success).map_err(|e| format!("invalid success pattern: {e}"))?,
            failure: failure
                .map(Regex::new)
                .transpose()
                .map_err(|e| format!("invalid failure pattern: {e}"))?,
        })
    }

    fn last_in_frame(
        &self,
        frame: &[u8],
        since: DateTime<Utc>,
    ) -> Result<Option<LogEvent>, String> {
        self.in_frame(frame, since, None, Selection::Latest)
    }

    fn in_frame(
        &self,
        frame: &[u8],
        since: DateTime<Utc>,
        until: Option<DateTime<Utc>>,
        selection: Selection<'_>,
    ) -> Result<Option<LogEvent>, String> {
        let mut last = None;
        let contains = match selection {
            Selection::Latest => None,
            Selection::First(LogWatch::Failures { contains } | LogWatch::Expect { contains }) => {
                contains
            }
        };
        for record in String::from_utf8_lossy(frame).split_inclusive('\n') {
            let (stamp, payload) = record
                .split_once(' ')
                .ok_or_else(|| "Docker log record has no timestamp".to_owned())?;
            let message = payload.strip_suffix('\n').unwrap_or(payload);
            // Docker delimits on LF. Keep any literal CR in the evidence while
            // matching CRLF-terminated lines the same way as the readiness probe.
            let text = payload.strip_suffix("\r\n").unwrap_or(message);
            let timestamp = DateTime::parse_from_rfc3339(stamp)
                .map_err(|e| format!("invalid Docker log timestamp: {e}"))?
                .to_utc();
            if timestamp < since || until.is_some_and(|end| timestamp > end) {
                continue;
            }
            if contains.is_some_and(|literal| !message.contains(literal)) {
                continue;
            }
            let event = if self.failure.as_ref().is_some_and(|re| re.is_match(text)) {
                LogEvent::Failure {
                    line: message.to_owned(),
                    timestamp,
                }
            } else if !matches!(selection, Selection::First(LogWatch::Failures { .. }))
                && self.success.is_match(text)
            {
                LogEvent::Success {
                    line: message.to_owned(),
                    timestamp,
                }
            } else {
                continue;
            };
            // Delivery order selects the marker even if the wall clock moved back.
            if let Selection::First(_) = selection {
                return Ok(Some(event));
            }
            last = Some(event);
        }
        Ok(last)
    }
}

async fn scan_history(
    docker: &DockerClient,
    run: &ContainerRun,
    patterns: &Patterns,
) -> Result<Option<LogEvent>, String> {
    let mut stream = docker.logs(&run.id, run.started_at, false);
    let mut last = None;
    while let Some(result) = stream.next().await {
        let frame = result.map_err(|e| format!("reading Docker logs: {e}"))?;
        if let Some(found) = patterns.last_in_frame(&frame, run.started_at)? {
            last = Some(found);
        }
    }
    Ok(last)
}

/// Read the latest readiness marker for a watch baseline, including its original evidence.
pub(crate) async fn latest_log(
    docker: &DockerClient,
    run: &ContainerRun,
    success: &str,
    failure: Option<&str>,
) -> Result<Option<LogEvent>, String> {
    let patterns = Patterns::new(success, failure)?;
    scan_history(docker, run, &patterns).await
}

async fn observe(
    docker: &DockerClient,
    run: &ContainerRun,
    patterns: &Patterns,
    follow: bool,
) -> Result<LogEvent, String> {
    if let Some(found) = scan_history(docker, run, patterns).await? {
        return Ok(found);
    }
    if !follow {
        return Err("success pattern not found in current-run logs".into());
    }

    // Replay from the same process boundary. Rows appended during the handoff
    // can share a second with older rows or carry an earlier timestamp.
    let mut stream = docker.logs(&run.id, run.started_at, true);
    while let Some(result) = stream.next().await {
        let frame = result.map_err(|e| format!("following Docker logs: {e}"))?;
        if let Some(observed) = patterns.last_in_frame(&frame, run.started_at)? {
            // A matching replayed row can precede a different already-written
            // marker. Read through the current tail before deciding either way.
            return match scan_history(docker, run, patterns).await? {
                Some(latest) => Ok(latest),
                None if matches!(observed, LogEvent::Failure { .. }) => Ok(observed),
                None => Err("readiness marker disappeared from current-run logs".into()),
            };
        }
    }
    Err("container log stream ended before a readiness marker".into())
}

/// Resume at the exact watch boundary and follow on the same Docker request.
/// The caller owns the watch deadline and can drop this future on completion.
pub(crate) async fn watch_log(
    docker: &DockerClient,
    run: &ContainerRun,
    success: &str,
    failure: Option<&str>,
    since: DateTime<Utc>,
    mode: LogWatch<'_>,
) -> Result<LogEvent, String> {
    observe_watch(docker, run, success, failure, since, None, mode)
        .await?
        .ok_or_else(|| {
            format!(
                "Docker log stream for container '{}' ended during watch",
                run.id
            )
        })
}

/// Read the closed watch window through the finish timestamp, including both ends.
pub(crate) async fn scan_watch_log(
    docker: &DockerClient,
    run: &ContainerRun,
    success: &str,
    failure: Option<&str>,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    mode: LogWatch<'_>,
) -> Result<Option<LogEvent>, String> {
    observe_watch(docker, run, success, failure, since, Some(until), mode).await
}

async fn observe_watch(
    docker: &DockerClient,
    run: &ContainerRun,
    success: &str,
    failure: Option<&str>,
    since: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
    mode: LogWatch<'_>,
) -> Result<Option<LogEvent>, String> {
    let patterns = Patterns::new(success, failure)?;
    let since = since.max(run.started_at);
    // Bollard's log options take whole seconds. Filter each timestamp locally for both
    // bounds so the finite history read includes the entire final second.
    let mut stream = docker.logs(&run.id, since, until.is_none());
    while let Some(result) = stream.next().await {
        let frame =
            result.map_err(|e| format!("reading Docker watch logs for '{}': {e}", run.id))?;
        if let Some(event) = patterns.in_frame(&frame, since, until, Selection::First(mode))? {
            return Ok(Some(event));
        }
    }
    Ok(None)
}

/// Scan current-run history, then wait for a marker if the operation permits.
/// The same deadline includes history, the scan/follow handoff and the live read.
pub async fn probe_log(
    docker: &DockerClient,
    run: &ContainerRun,
    success: &str,
    failure: Option<&str>,
    timeout: Duration,
    follow: bool,
) -> (ProbeResult, Vec<String>) {
    let start = Instant::now();
    let observed = match Patterns::new(success, failure) {
        Ok(patterns) => {
            match tokio::time::timeout(timeout, observe(docker, run, &patterns, follow)).await {
                Ok(result) => result,
                Err(_) => Err("log probe timed out waiting for current-run evidence".into()),
            }
        }
        Err(error) => Err(error),
    };
    let duration_ms = start.elapsed().as_millis() as u64;
    match observed {
        Ok(LogEvent::Success { line, .. }) => (
            ProbeResult::Ok { duration_ms },
            vec![line.trim().to_owned()],
        ),
        Ok(LogEvent::Failure { line, .. }) => (
            ProbeResult::Failed {
                error: "failure pattern matched".into(),
                duration_ms,
            },
            vec![line.trim().to_owned()],
        ),
        Err(error) => (ProbeResult::Failed { error, duration_ms }, Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutoff_is_inclusive_to_a_nanosecond_and_patterns_only_see_messages() {
        let since = "2026-12-02T12:34:56.555000001Z".parse().unwrap();
        let patterns = Patterns::new("^READY$", Some("FAIL")).unwrap();
        let current = |frame: &[u8]| {
            patterns
                .last_in_frame(frame, since)
                .unwrap()
                .map(|event| matches!(event, LogEvent::Success { .. }))
        };
        assert!(current(b"2026-12-02T12:34:56.555000000Z READY\n").is_none());
        assert_eq!(
            current(b"2026-12-02T12:34:56.555000001Z READY\n"),
            Some(true)
        );
        assert_eq!(
            current(b"2026-12-02T12:34:57Z FAIL\n2026-12-02T12:34:56.999Z READY\n"),
            Some(true)
        );
        assert_eq!(
            current(b"2026-12-02T12:34:57Z READY\n2026-12-02T12:34:56.999Z FAIL\n"),
            Some(false)
        );
    }

    #[test]
    fn overlapping_patterns_fail_and_unverifiable_records_are_errors() {
        let since = "2026-12-02T12:34:56Z".parse().unwrap();
        let patterns = Patterns::new("READY", Some("NOT READY")).unwrap();
        assert!(matches!(
            patterns
                .last_in_frame(b"2026-12-02T12:34:56Z NOT READY\n", since)
                .unwrap(),
            Some(LogEvent::Failure { .. })
        ));
        assert!(
            patterns
                .last_in_frame(b"READY without a Docker timestamp\n", since)
                .is_err()
        );
        assert!(Patterns::new("READY", Some("[")).is_err());
    }

    #[test]
    fn watches_keep_the_first_relevant_marker_and_match_correlation_literally() {
        let since = "2026-12-02T12:34:56.100000001Z".parse().unwrap();
        let until = "2026-12-02T12:34:56.900000001Z".parse().unwrap();
        let frame = concat!(
            "2026-12-02T12:34:56.100000000Z FAIL stale job[42]\n",
            "2026-12-02T12:34:56.900000002Z READY past finish job[42]\n",
            "2026-12-02T12:34:56.500000000Z READY job4\n",
            "2026-12-02T12:34:56.500000000Z FAIL job4\n",
            "2026-12-02T12:34:56.900000001Z   FAIL job[42]  \t\r\n",
            "2026-12-02T12:34:56.100000001Z READY job[42]\n",
        );
        let patterns = Patterns::new("READY", Some("FAIL")).unwrap();
        let first = |mode| {
            patterns
                .in_frame(frame.as_bytes(), since, Some(until), Selection::First(mode))
                .unwrap()
        };
        assert_eq!(
            first(LogWatch::Failures { contains: None }),
            Some(LogEvent::Failure {
                line: "FAIL job4".into(),
                timestamp: "2026-12-02T12:34:56.5Z".parse().unwrap(),
            })
        );
        assert_eq!(
            first(LogWatch::Expect {
                contains: Some("job[42]")
            }),
            Some(LogEvent::Failure {
                line: "  FAIL job[42]  \t\r".into(),
                timestamp: until
            })
        );
        assert_eq!(
            first(LogWatch::Failures {
                contains: Some("job[42]")
            }),
            first(LogWatch::Expect {
                contains: Some("job[42]")
            })
        );
        assert_eq!(
            first(LogWatch::Expect { contains: None }),
            Some(LogEvent::Success {
                line: "READY job4".into(),
                timestamp: "2026-12-02T12:34:56.5Z".parse().unwrap(),
            })
        );
    }

    #[tokio::test]
    async fn follows_and_scans_the_pinned_epoch_and_reports_a_live_eof() {
        use axum::Router;
        use axum::extract::{OriginalUri, Query};
        use axum::routing::get;
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let run = ContainerRun {
            id: "pinned-id".into(),
            started_at: "2026-12-02T12:34:56.200000001Z".parse().unwrap(),
        };
        let start = run.started_at - chrono::Duration::seconds(2);
        let finish = "2026-12-02T12:34:56.300000001Z".parse().unwrap();
        let expected_since = run.started_at.timestamp().to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let app = Router::new().fallback(get(
            move |OriginalUri(uri): OriginalUri, Query(query): Query<HashMap<String, String>>| {
                assert!(uri.path().ends_with("/containers/pinned-id/logs"));
                assert_eq!(query["since"], expected_since);
                assert_eq!(query["timestamps"], "true");
                recorded.lock().unwrap().push(query["follow"].clone());
                async {
                    concat!(
                        "2026-12-02T12:34:56.200000000Z FAIL old process\n",
                        "2026-12-02T12:34:56.200000001Z READY this process\n",
                        "2026-12-02T12:34:56.300000002Z FAIL after finish\n",
                    )
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let docker = DockerClient::over_http(&address);
        let checks = async {
            let live = |mode| watch_log(&docker, &run, "READY", Some("FAIL"), start, mode);
            let success = live(LogWatch::Expect { contains: None }).await.unwrap();
            assert_eq!(
                success,
                LogEvent::Success {
                    line: "READY this process".into(),
                    timestamp: run.started_at,
                }
            );
            let failure = scan_watch_log(
                &docker,
                &run,
                "READY",
                Some("FAIL"),
                start,
                finish,
                LogWatch::Failures { contains: None },
            )
            .await
            .unwrap();
            assert_eq!(failure, None);
            let eof = live(LogWatch::Expect {
                contains: Some("missing"),
            })
            .await
            .unwrap_err();
            assert!(eof.contains("ended during watch"), "{eof}");
        };
        tokio::select! {
            _ = checks => (),
            _ = async { axum::serve(listener, app).await } => panic!("log server closed early"),
        }
        assert_eq!(*requests.lock().unwrap(), ["true", "false", "true"]);
    }

    #[tokio::test]
    async fn follow_uses_the_last_queued_marker_in_either_order() {
        check_handoff("READY", "FAILED").await;
        check_handoff("FAILED", "READY").await;
    }

    async fn check_handoff(first: &'static str, last: &'static str) {
        use axum::Router;
        use axum::extract::{OriginalUri, Query};
        use axum::routing::get;
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let app = Router::new().fallback(get(
            move |OriginalUri(uri): OriginalUri, Query(query): Query<HashMap<String, String>>| {
                let index = {
                    let mut requests = recorded.lock().unwrap();
                    requests.push((uri.path().to_string(), query));
                    requests.len() - 1
                };
                async move {
                    match index {
                        0 => "2026-12-02T12:34:55.100Z READY\n2026-12-02T12:34:56.399Z starting\n"
                            .into(),
                        1 => format!(
                            "2026-12-02T12:34:56.399Z starting\n2026-12-02T12:34:55.400Z {first}\n"
                        ),
                        2 => format!(
                            "2026-12-02T12:34:55.400Z {first}\n2026-12-02T12:34:55.299Z {last}\n"
                        ),
                        _ => panic!("unexpected log request"),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let docker = DockerClient::over_http(&address);
        let run = ContainerRun {
            id: "current-id".into(),
            started_at: "2026-12-02T12:34:55.200Z".parse().unwrap(),
        };
        let (result, lines) = tokio::select! {
            result = probe_log(&docker, &run, "^READY$", Some("^FAILED$"), Duration::from_secs(2), true) => result,
            _ = async { axum::serve(listener, app).await } => panic!("log server closed early"),
        };
        assert_eq!(matches!(result, ProbeResult::Ok { .. }), last == "READY");
        assert_eq!(lines, [last]);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for (path, query) in requests.iter() {
            assert!(path.ends_with("/containers/current-id/logs"));
            assert_eq!(query["timestamps"], "true");
            assert_eq!(query["since"], run.started_at.timestamp().to_string());
        }
        assert_eq!(requests[0].1["follow"], "false");
        assert_eq!(requests[1].1["follow"], "true");
        assert_eq!(requests[2].1["follow"], "false");
    }
}
