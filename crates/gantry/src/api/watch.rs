//! A watch belongs to one client and pins the processes that supplied its baseline.
//! All observation futures are owned by the socket. Dropping it cancels their Docker reads.
use std::{sync::Arc, time::Duration};

use axum::{
    extract::{
        Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use chrono::{DateTime, Utc};
use futures::{FutureExt, StreamExt, TryStreamExt, future::BoxFuture, stream::FuturesUnordered};
use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::{AppState, routes::default_timeout};
use crate::{
    config::ProbeConfig,
    docker::{ContainerInfo, ContainerRun, DockerClient},
    error::GantryError,
    model::ProbeRef,
    probe::{
        ProbeResult,
        log::{LogEvent, LogWatch, latest_log, scan_watch_log, watch_log},
        run_probe,
    },
};

#[derive(Deserialize)]
pub(super) struct WatchQuery {
    #[serde(default = "default_timeout")]
    timeout: u64,
    expect: Option<String>,
    contains: Option<String>,
}

pub(super) async fn upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Path(target): Path<String>,
    Query(query): Query<WatchQuery>,
) -> crate::error::Result<Response> {
    if !state.config.targets.contains_key(&target) {
        return Err(GantryError::NotFound(format!(
            "target '{target}' not found"
        )));
    }
    let probes = state.graph.flatten_target(&target, &state.config);
    let expected = match query.expect {
        None => None,
        Some(key) => Some(
            probes
                .iter()
                .find(|p| {
                    p.to_string() == key
                        && matches!(
                            state.config.services[&p.service].probes[&p.probe].probe,
                            ProbeConfig::Log { .. }
                        )
                })
                .cloned()
                .ok_or_else(|| {
                    GantryError::Validation(format!(
                        "expected log probe '{key}' must belong to target '{target}'"
                    ))
                })?,
        ),
    };
    if query
        .contains
        .as_ref()
        .is_some_and(|s| expected.is_none() || s.is_empty())
    {
        return Err(GantryError::Validation(
            "contains requires an expected probe and a nonempty literal".into(),
        ));
    }
    if query.timeout == 0 {
        return Err(GantryError::Validation("timeout must be positive".into()));
    }
    let deadline = crate::ops::deadline_after(Duration::from_secs(query.timeout))?;
    let watch = Watch {
        state,
        target,
        probes,
        expected,
        contains: query.contains,
        deadline,
    };
    Ok(ws.on_upgrade(move |socket| watch.serve(socket)))
}

struct Watch {
    state: Arc<AppState>,
    target: String,
    probes: Vec<ProbeRef>,
    expected: Option<ProbeRef>,
    contains: Option<String>,
    deadline: Instant,
}

type Runs = IndexMap<String, ContainerRun>;
type Check<T> = Result<T, Verdict>;

/// A known failure must be reported even if an earlier service's Docker read hangs.
async fn collect_checks<T>(
    checks: impl Iterator<Item = impl Future<Output = Check<T>>>,
) -> Check<Vec<T>> {
    checks.collect::<FuturesUnordered<_>>().try_collect().await
}

#[derive(Default, Serialize)]
struct Evidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: Option<DateTime<Utc>>,
}

#[derive(PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum ResultKind {
    Ok,
    Failed,
    Timeout,
}

enum Phase<'a> {
    Baseline,
    AwaitingMatch(&'a ProbeRef),
    AwaitingFinish,
    CheckingFinish,
}

#[derive(Serialize)]
struct Verdict {
    result: ResultKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(flatten)]
    evidence: Evidence,
}

impl Verdict {
    fn ok() -> Self {
        Self {
            result: ResultKind::Ok,
            error: None,
            evidence: Evidence::default(),
        }
    }

    fn failed(error: impl Into<String>) -> Self {
        Self {
            result: ResultKind::Failed,
            error: Some(error.into()),
            ..Self::ok()
        }
    }

    fn at_service(mut self, service: &str) -> Self {
        self.evidence.service = Some(service.into());
        self
    }

    fn at_probe(mut self, probe: &ProbeRef) -> Self {
        self.evidence.probe = Some(probe.to_string());
        self.at_service(&probe.service)
    }

    fn log(probe: &ProbeRef, event: LogEvent) -> Self {
        let (mut verdict, line, timestamp) = match event {
            LogEvent::Success { line, timestamp } => (Self::ok(), line, timestamp),
            LogEvent::Failure { line, timestamp } => {
                (Self::failed("failure pattern matched"), line, timestamp)
            }
        };
        verdict.evidence.line = Some(line);
        verdict.evidence.timestamp = Some(timestamp);
        verdict.at_probe(probe)
    }
}

struct LogRule<'a> {
    probe: &'a ProbeRef,
    run: &'a ContainerRun,
    success: &'a str,
    failure: Option<&'a str>,
    since: DateTime<Utc>,
    mode: LogWatch<'a>,
}

impl LogRule<'_> {
    async fn follow(&self, docker: &DockerClient) -> Verdict {
        match watch_log(
            docker,
            self.run,
            self.success,
            self.failure,
            self.since,
            self.mode,
        )
        .await
        {
            Ok(event) => Verdict::log(self.probe, event),
            Err(error) => Verdict::failed(error).at_probe(self.probe),
        }
    }

    async fn scan(&self, docker: &DockerClient, until: DateTime<Utc>) -> Check<Option<Verdict>> {
        let event = scan_watch_log(
            docker,
            self.run,
            self.success,
            self.failure,
            self.since,
            until,
            self.mode,
        )
        .await
        .map_err(|e| Verdict::failed(e).at_probe(self.probe))?;
        match event.map(|e| Verdict::log(self.probe, e)) {
            Some(verdict) if verdict.result != ResultKind::Ok => Err(verdict),
            other => Ok(other),
        }
    }
}

fn event_message<T: Serialize>(event: &'static str, target: &str, data: &T) -> Message {
    #[derive(Serialize)]
    struct Event<'a, T> {
        event: &'static str,
        target: &'a str,
        #[serde(flatten)]
        data: &'a T,
    }
    Message::Text(
        serde_json::to_string(&Event {
            event,
            target,
            data,
        })
        .unwrap()
        .into(),
    )
}

impl Watch {
    async fn serve(self, mut socket: WebSocket) {
        let mut phase = Phase::Baseline;
        let outcome = match timeout_at(self.deadline, self.observe(&mut socket, &mut phase)).await {
            Ok(Ok(None)) => return, // Disconnected.
            Ok(Ok(Some(verdict))) | Ok(Err(verdict)) if Instant::now() < self.deadline => verdict,
            _ => {
                let mut verdict = match phase {
                    Phase::Baseline => {
                        Verdict::failed("watch deadline expired checking initial readiness")
                    }
                    Phase::AwaitingMatch(probe) => {
                        Verdict::failed("watch deadline expired waiting for the expected log match")
                            .at_probe(probe)
                    }
                    Phase::AwaitingFinish => {
                        Verdict::failed("watch deadline expired waiting for the test to finish")
                    }
                    Phase::CheckingFinish => {
                        Verdict::failed("watch deadline expired verifying final evidence")
                    }
                };
                verdict.result = ResultKind::Timeout;
                verdict
            }
        };
        let reply = event_message("finished", &self.target, &outcome);
        let _ = timeout(Duration::from_secs(1), socket.send(reply)).await;
    }

    async fn observe<'a>(
        &'a self,
        socket: &mut WebSocket,
        phase: &mut Phase<'a>,
    ) -> Check<Option<Verdict>> {
        let health_since = Utc::now();
        let runs = tokio::select! {
            runs = self.baseline(health_since) => runs?,
            control = finish_requested(socket) => return match control? {
                true => Err(Verdict::failed("finish received before watch armed")),
                false => Ok(None),
            },
        };
        let armed_at = Utc::now();
        if armed_at < health_since {
            return Err(Verdict::failed("clock moved backwards during watch setup"));
        }
        let rules = self.log_rules(&runs, health_since, armed_at);
        let armed = serde_json::json!({"event":"armed", "target":self.target, "since":armed_at});
        if socket
            .send(Message::Text(armed.to_string().into()))
            .await
            .is_err()
        {
            return Ok(None);
        }

        *phase = self
            .expected
            .as_ref()
            .map_or(Phase::AwaitingFinish, Phase::AwaitingMatch);
        let docker = &self.state.docker;
        let mut observations = self.observations(&runs, &rules);
        let mut observed = None;
        loop {
            tokio::select! {
                biased;
                Some(verdict) = observations.next(), if !observations.is_empty() => {
                    if verdict.result != ResultKind::Ok { return Err(verdict); }
                    let matched = event_message("matched", &self.target, &verdict.evidence);
                    if socket.send(matched).await.is_err() { return Ok(None); }
                    observed = Some(verdict);
                    *phase = Phase::AwaitingFinish;
                }
                control = finish_requested(socket) => {
                    if !control? { return Ok(None); }
                    break;
                }
            }
        }

        // The client's finish can reach us before Docker delivers the preceding log
        // frame. Audit the closed interval before reporting any successful verdict.
        *phase = Phase::CheckingFinish;
        let until = Utc::now();
        if until < armed_at {
            return Err(Verdict::failed("clock moved backwards during watch"));
        }
        let finish = async {
            let audit = collect_checks(rules.iter().map(|rule| rule.scan(docker, until)));
            let (matches, _) = futures::try_join!(audit, self.sample(&runs, false))?;
            // Both the final TCP sample and the log audit must belong to these runs.
            self.verify_runs(&runs).await?;
            Ok::<_, Verdict>(matches.into_iter().flatten().next())
        };
        tokio::pin!(finish);
        let closed = disconnected(socket);
        tokio::pin!(closed);
        loop {
            tokio::select! {
                biased;
                Some(verdict) = observations.next(), if !observations.is_empty() => {
                    if verdict.evidence.timestamp.is_some_and(|time| time > until) { continue; }
                    if verdict.result != ResultKind::Ok { return Err(verdict); }
                    observed = Some(verdict);
                }
                final_match = &mut finish => {
                    let matched = final_match?.or_else(|| observed.filter(|v| v.evidence.timestamp.is_some_and(|t| t <= until)));
                    return match (matched, &self.expected) {
                        (Some(verdict), _) => Ok(Some(verdict)),
                        (None, Some(probe)) => Err(Verdict::failed("expected log match was not observed").at_probe(probe)),
                        (None, None) => Ok(Some(Verdict::ok())),
                    };
                }
                _ = &mut closed => return Ok(None),
            }
        }
    }

    async fn running(&self, service: &str) -> Check<ContainerRun> {
        let name = &self.state.config.services[service].container;
        let error = match self.state.docker.inspect_container(name).await {
            Ok(Some(ContainerInfo::Running { run, .. })) => return Ok(run),
            Ok(Some(ContainerInfo::Exited { exit_code, .. })) => {
                format!("container stopped (exit code {exit_code})")
            }
            Ok(Some(ContainerInfo::Unavailable { status, .. })) => format!("container is {status}"),
            Ok(None) => "container not found".into(),
            Err(error) => error.to_string(),
        };
        Err(Verdict::failed(error).at_service(service))
    }

    async fn baseline(&self, admitted: DateTime<Utc>) -> Check<Runs> {
        let services: IndexSet<_> = self.probes.iter().map(|p| &p.service).collect();
        let runs: Runs = collect_checks(services.into_iter().map(|name| async move {
            let run = self.running(name).await?;
            if run.started_at >= admitted {
                return Err(
                    Verdict::failed("container started or restarted while arming watch")
                        .at_service(name),
                );
            }
            Ok((name.clone(), run))
        }))
        .await?
        .into_iter()
        .collect();
        self.sample(&runs, true).await?;
        self.verify_runs(&runs).await?;
        Ok(runs)
    }

    async fn verify_run(&self, service: &str, pinned: &ContainerRun) -> Check<()> {
        if self.running(service).await? != *pinned {
            return Err(Verdict::failed("container restarted or was replaced").at_service(service));
        }
        Ok(())
    }

    async fn verify_runs(&self, runs: &Runs) -> Check<()> {
        collect_checks(
            runs.iter()
                .map(|(service, pinned)| self.verify_run(service, pinned)),
        )
        .await?;
        Ok(())
    }

    fn config(&self, probe: &ProbeRef) -> &ProbeConfig {
        &self.state.config.services[&probe.service].probes[&probe.probe].probe
    }

    async fn sample_probe(&self, probe: &ProbeRef, run: &ContainerRun) -> Check<()> {
        let config = self.config(probe);
        let docker = &self.state.docker;
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        let defaults = &self.state.config.defaults;
        match config {
            ProbeConfig::Log {
                success, failure, ..
            } => {
                let budget = config.timeout(defaults).unwrap_or(remaining).min(remaining);
                let read = latest_log(docker, run, success, failure.as_deref());
                let event = timeout(budget, read)
                    .await
                    .map_err(|_| Verdict::failed("readiness log check timed out").at_probe(probe))?
                    .map_err(|e| Verdict::failed(e).at_probe(probe))?;
                match event {
                    Some(LogEvent::Success { .. }) => Ok(()),
                    Some(event) => Err(Verdict::log(probe, event)),
                    None => Err(
                        Verdict::failed("success pattern not found in current-run logs")
                            .at_probe(probe),
                    ),
                }
            }
            ProbeConfig::Tcp { .. } => {
                let check = run_probe(
                    docker,
                    &probe.service,
                    run,
                    config,
                    remaining,
                    defaults,
                    false,
                )
                .await;
                match check.result {
                    ProbeResult::Ok { .. } => Ok(()),
                    ProbeResult::Failed { error, .. } => {
                        Err(Verdict::failed(error).at_probe(probe))
                    }
                }
            }
            ProbeConfig::Meta => Ok(()),
        }
    }

    // Readiness logs count once at entry. TCP checks also sample live health.
    async fn sample(&self, runs: &Runs, baseline: bool) -> Check<()> {
        let probes = self.probes.iter().filter(|p| {
            matches!(self.config(p), ProbeConfig::Tcp { .. })
                || (baseline
                    && Some(*p) != self.expected.as_ref()
                    && matches!(self.config(p), ProbeConfig::Log { .. }))
        });
        collect_checks(probes.map(|p| self.sample_probe(p, &runs[&p.service]))).await?;
        Ok(())
    }

    fn observations<'a>(
        &'a self,
        runs: &'a Runs,
        rules: &'a [LogRule<'a>],
    ) -> FuturesUnordered<BoxFuture<'a, Verdict>> {
        let observations = FuturesUnordered::new();
        for rule in rules {
            observations.push(
                async move {
                    let verdict = rule.follow(&self.state.docker).await;
                    if verdict.result == ResultKind::Ok
                        && let Err(failure) = self.verify_run(&rule.probe.service, rule.run).await
                    {
                        return failure;
                    }
                    verdict
                }
                .boxed(),
            );
        }
        for (service, pinned) in runs {
            observations.push(poll_health(move || self.verify_run(service, pinned)).boxed());
        }
        for probe in &self.probes {
            if matches!(self.config(probe), ProbeConfig::Tcp { .. }) {
                observations.push(
                    poll_health(move || self.sample_probe(probe, &runs[&probe.service])).boxed(),
                );
            }
        }
        observations
    }

    fn log_rules<'a>(
        &'a self,
        runs: &'a Runs,
        health_since: DateTime<Utc>,
        armed_at: DateTime<Utc>,
    ) -> Vec<LogRule<'a>> {
        let mut rules = Vec::new();
        for probe in &self.probes {
            let config = self.config(probe);
            let ProbeConfig::Log {
                success, failure, ..
            } = config
            else {
                continue;
            };
            let expected = Some(probe) == self.expected.as_ref();
            let contains = if expected {
                self.contains.as_deref()
            } else {
                None
            };
            let rule = |mode| LogRule {
                probe,
                run: &runs[&probe.service],
                success,
                failure: failure.as_deref(),
                since: if expected { armed_at } else { health_since },
                mode,
            };
            if expected {
                rules.push(rule(LogWatch::Expect { contains }));
            }
            // A job can emit success before the test exits. Continue observing its
            // correlated failures alongside the other health checks until finish.
            if failure.is_some() {
                rules.push(rule(LogWatch::Failures { contains }));
            }
        }
        rules
    }
}

// Each sample runs on its own schedule. A slow container cannot delay its peers.
async fn poll_health<F: Future<Output = Check<()>>>(mut check: impl FnMut() -> F) -> Verdict {
    loop {
        sleep(Duration::from_secs(1)).await;
        if let Err(failure) = check().await {
            return failure;
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum Command {
    Finish,
}

async fn finish_requested(socket: &mut WebSocket) -> Check<bool> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Text(input))) if serde_json::from_str::<Command>(&input).is_ok() => {
                return Ok(true);
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return Ok(false),
            _ => return Err(Verdict::failed("expected a JSON finish action")),
        }
    }
}

async fn disconnected(socket: &mut WebSocket) {
    while let Some(Ok(message)) = socket.recv().await {
        if matches!(message, Message::Close(_)) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::SinkExt;
    use serde_json::Value;
    use tokio_tungstenite::tungstenite::Message as Frame;

    use super::*;
    use crate::docker::fake::Step;
    use crate::testing::{Scenario, open_port};

    /// A worker with a TCP listener, a boot marker and a correlated job probe.
    const WORKER: &str = r#"
services:
  worker:
    container: worker
    probes:
      port: {probe: {type: tcp, host: 127.0.0.1, port: PORT, timeout: 1s}}
      boot: {probe: {type: log, success: '^listening$', failure: '^FATAL', timeout: 1s}}
      job:
        readiness: false
        probe: {type: log, success: '^job done ', failure: '^job failed ', timeout: 1s}
targets:
  workers: {probes: [worker.ready]}
  worker-job: {probes: [worker.ready, worker.job]}
  port: {probes: [worker.port]}
"#;

    /// A running, listening worker. Keep the listener for the port to stay open.
    async fn worker() -> (Scenario, tokio::net::TcpListener) {
        let (listener, port) = open_port().await;
        let config = WORKER.replace("PORT", &port.to_string());
        let scenario = Scenario::new(&config, |docker| {
            docker.on_start("worker", [Step::log("listening")]);
            docker.start("worker");
        })
        .await;
        (scenario, listener)
    }

    struct Client(
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    );

    impl Client {
        async fn watch(scenario: &Scenario, target: &str, query: &str) -> Self {
            let address = scenario.serve().await;
            let url = format!("ws://{address}/api/watch/target/{target}?{query}");
            let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            Self(socket)
        }

        async fn next(&mut self) -> Value {
            let frame = timeout(Duration::from_secs(3), self.0.next())
                .await
                .expect("a watch message")
                .expect("an open socket")
                .unwrap();
            serde_json::from_str(frame.to_text().unwrap()).unwrap()
        }

        async fn armed(&mut self) {
            let armed = self.next().await;
            assert_eq!(armed["event"], "armed", "{armed}");
        }

        async fn finish(&mut self) -> Value {
            let finish = Frame::text(r#"{"action":"finish"}"#);
            self.0.send(finish).await.unwrap();
            self.next().await
        }
    }

    #[tokio::test]
    async fn a_quiet_watch_arms_and_finishes_ok() {
        let (scenario, _port) = worker().await;
        let mut client = Client::watch(&scenario, "workers", "timeout=5").await;
        client.armed().await;
        let finished = client.finish().await;
        assert_eq!(finished["event"], "finished");
        assert_eq!(finished["target"], "workers");
        assert_eq!(finished["result"], "ok", "{finished}");
    }

    #[tokio::test]
    async fn a_failure_line_during_the_watch_fails_it_with_the_line() {
        let (scenario, _port) = worker().await;
        let mut client = Client::watch(&scenario, "workers", "timeout=5").await;
        client.armed().await;
        scenario.docker.log("worker", "FATAL: out of memory");
        let finished = client.next().await;
        assert_eq!(finished["event"], "finished");
        assert_eq!(finished["result"], "failed");
        assert_eq!(finished["error"], "failure pattern matched");
        assert_eq!(finished["probe"], "worker.boot");
        assert_eq!(finished["line"], "FATAL: out of memory");
    }

    #[tokio::test]
    async fn an_expected_marker_matches_only_its_correlated_line() {
        let (scenario, _port) = worker().await;
        let query = "timeout=5&expect=worker.job&contains=job-42";
        let mut client = Client::watch(&scenario, "worker-job", query).await;
        client.armed().await;
        scenario.docker.log("worker", "job done job-41");
        scenario.docker.log("worker", "job done job-42");
        let matched = client.next().await;
        assert_eq!(matched["event"], "matched", "{matched}");
        assert_eq!(matched["probe"], "worker.job");
        assert_eq!(matched["line"], "job done job-42");
        let finished = client.finish().await;
        assert_eq!(finished["result"], "ok", "{finished}");
        assert_eq!(finished["line"], "job done job-42");
    }

    #[tokio::test]
    async fn an_unfinished_watch_times_out_at_its_deadline() {
        let (scenario, _port) = worker().await;
        let mut client = Client::watch(&scenario, "workers", "timeout=1").await;
        client.armed().await;
        let finished = client.next().await;
        assert_eq!(finished["result"], "timeout", "{finished}");
        assert_eq!(
            finished["error"],
            "watch deadline expired waiting for the test to finish"
        );
    }

    #[tokio::test]
    async fn a_restart_during_the_watch_fails_it() {
        let (scenario, _port) = worker().await;
        let mut client = Client::watch(&scenario, "workers", "timeout=5").await;
        client.armed().await;
        scenario.docker.restart("worker");
        let finished = client.next().await;
        assert_eq!(finished["result"], "failed", "{finished}");
        assert_eq!(finished["probe"], "worker.boot");
        let error = finished["error"].as_str().unwrap();
        assert!(error.ends_with("ended during watch"), "{error}");
    }

    #[tokio::test]
    async fn finish_rejects_a_process_restarted_between_samples() {
        let (scenario, _port) = worker().await;
        // No log rule follows the worker; only the run identity can tell.
        let mut client = Client::watch(&scenario, "port", "timeout=5").await;
        client.armed().await;
        scenario.docker.restart("worker");
        let finished = client.finish().await;
        assert_eq!(finished["result"], "failed", "{finished}");
        assert_eq!(finished["service"], "worker");
        assert_eq!(finished["error"], "container restarted or was replaced");
    }
}
