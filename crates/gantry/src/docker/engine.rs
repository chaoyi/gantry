//! The Docker Engine API through bollard.

use std::collections::HashMap;

use bollard::Docker;
use bollard::container::{LogsOptions, StartContainerOptions, StopContainerOptions};
use bollard::models::{ContainerInspectResponse, ContainerStateStatusEnum as Status};
use bollard::system::EventsOptions;
use chrono::{DateTime, Datelike, Utc};
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};

use super::{
    ContainerEvent, ContainerInfo, ContainerRun, ContainerRuntime, EventStream, LogStream,
};
use crate::error::{GantryError, Result};

pub(super) struct DockerEngine {
    docker: Docker,
}

impl DockerEngine {
    /// The engine at `DOCKER_HOST` (`unix://`, `tcp://` or `http://`, without
    /// TLS), or the local socket.
    pub(super) fn connect() -> Result<Self> {
        let docker =
            Docker::connect_with_defaults().map_err(|e| GantryError::Docker(e.to_string()))?;
        Ok(Self { docker })
    }

    #[cfg(test)]
    pub(super) fn over_http(address: &str) -> Self {
        let docker = Docker::connect_with_http(address, 2, bollard::API_DEFAULT_VERSION).unwrap();
        Self { docker }
    }
}

impl ContainerRuntime for DockerEngine {
    fn inspect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<ContainerInfo>>> {
        async move {
            match self.docker.inspect_container(name, None).await {
                Ok(info) => ContainerInfo::from_inspect(name, info).map(Some),
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
        .boxed()
    }

    fn start<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        async move {
            self.docker
                .start_container(name, None::<StartContainerOptions<String>>)
                .await?;
            Ok(())
        }
        .boxed()
    }

    fn stop<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        async move {
            let opts = StopContainerOptions { t: 10 };
            self.docker.stop_container(name, Some(opts)).await?;
            Ok(())
        }
        .boxed()
    }

    fn logs(&self, container: &str, since: DateTime<Utc>, follow: bool) -> LogStream {
        let options = LogsOptions::<String> {
            follow,
            stdout: true,
            stderr: true,
            since: since.timestamp(),
            timestamps: true,
            tail: "all".into(),
            ..Default::default()
        };
        self.docker
            .logs(container, Some(options))
            .map(|frame| {
                frame
                    .map(|output| output.into_bytes().to_vec())
                    .map_err(|e| e.to_string())
            })
            .boxed()
    }

    fn events(&self, since: i64) -> EventStream {
        let filters = HashMap::from([
            ("type", vec!["container"]),
            (
                "event",
                vec!["start", "die", "destroy", "pause", "unpause", "rename"],
            ),
        ]);
        let options = EventsOptions {
            since: Some(since.to_string()),
            filters,
            ..Default::default()
        };
        self.docker
            .events(Some(options))
            .filter_map(|event| async move {
                match event {
                    Ok(event) => event.actor.map(|actor| {
                        let attributes = actor.attributes.unwrap_or_default();
                        Ok(ContainerEvent {
                            id: actor.id,
                            names: ["name", "oldName"]
                                .iter()
                                .filter_map(|key| attributes.get(*key).cloned())
                                .collect(),
                        })
                    }),
                    Err(e) => Some(Err(e.to_string())),
                }
            })
            .boxed()
    }
}

impl ContainerInfo {
    fn from_inspect(name: &str, info: ContainerInspectResponse) -> Result<Self> {
        let state = info.state.ok_or_else(|| {
            GantryError::Docker(format!("container '{name}' inspect omitted State"))
        })?;
        let running = state.running.ok_or_else(|| {
            GantryError::Docker(format!("container '{name}' inspect omitted Running"))
        })?;
        let started_at = docker_time(name, "StartedAt", state.started_at.as_deref())?;
        let id = info.id.filter(|id| !id.is_empty()).ok_or_else(|| {
            GantryError::Docker(format!("container '{name}' inspect omitted its ID"))
        })?;
        let run = started_at.map(|started_at| ContainerRun {
            id: id.clone(),
            started_at,
        });
        let unavailable = match state.status {
            Some(Status::REMOVING) => Some("removing"),
            Some(Status::RESTARTING) => Some("restarting"),
            Some(Status::DEAD) => Some("dead"),
            Some(Status::PAUSED) => Some("paused"),
            _ if state.restarting == Some(true) => Some("restarting"),
            _ if state.dead == Some(true) => Some("dead"),
            _ if state.paused == Some(true) => Some("paused"),
            _ => None,
        };
        if let Some(status) = unavailable {
            return Ok(Self::Unavailable { run, status });
        }
        let finished_at = docker_time(name, "FinishedAt", state.finished_at.as_deref())?;
        if running {
            return run
                .map(|run| Self::Running { run, finished_at })
                .ok_or_else(|| {
                    GantryError::Docker(format!(
                        "running container '{name}' has no valid StartedAt"
                    ))
                });
        }
        Ok(Self::Exited {
            id,
            run,
            exit_code: state.exit_code.unwrap_or(0),
            finished_at,
        })
    }
}

fn docker_time(name: &str, field: &str, value: Option<&str>) -> Result<Option<DateTime<Utc>>> {
    let time = value
        .filter(|s| !s.is_empty())
        .map(|s| {
            DateTime::parse_from_rfc3339(s)
                .map(|dt| dt.to_utc())
                .map_err(|e| GantryError::Docker(format!("invalid {field} for '{name}': {e}")))
        })
        .transpose()?;
    // Docker uses Go's zero time for a process that has never started or exited.
    Ok(time.filter(|dt| dt.year() != 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn inspect(id: Option<&str>, running: bool, started: Option<&str>) -> Result<ContainerInfo> {
        let response = serde_json::from_value(json!({
            "Id": id, "State": { "Running": running, "StartedAt": started, "ExitCode": 0 }
        }))
        .unwrap();
        ContainerInfo::from_inspect("worker", response)
    }

    #[test]
    fn inspection_keeps_process_identity_at_docker_precision() {
        let ContainerInfo::Running { run, .. } =
            inspect(Some("abc"), true, Some("2026-12-02T12:34:56.000000001Z")).unwrap()
        else {
            panic!("expected running container")
        };
        assert_eq!(run.id, "abc");
        assert_eq!(run.started_at.timestamp_subsec_nanos(), 1);
    }

    #[test]
    fn inspection_keeps_when_an_exited_process_finished() {
        let response = serde_json::from_value(json!({
            "Id": "abc",
            "State": {
                "Running": false, "ExitCode": 23,
                "StartedAt": "2026-12-02T12:34:55Z",
                "FinishedAt": "2026-12-02T12:34:56.000000002Z"
            }
        }))
        .unwrap();
        let ContainerInfo::Exited {
            finished_at: Some(at),
            exit_code,
            ..
        } = ContainerInfo::from_inspect("worker", response).unwrap()
        else {
            panic!("expected exited process with a finish time")
        };
        assert_eq!(exit_code, 23);
        assert_eq!(at.timestamp_subsec_nanos(), 2);
    }

    #[test]
    fn running_inspection_retains_the_previous_exit_across_a_fast_restart() {
        let response = serde_json::from_value(json!({
            "Id": "abc",
            "State": {
                "Running": true, "Restarting": false,
                "StartedAt": "2026-12-03T03:01:39.083957395Z",
                "FinishedAt": "2026-12-03T03:01:38.853173606Z"
            }
        }))
        .unwrap();
        let ContainerInfo::Running {
            run,
            finished_at: Some(previous_exit),
        } = ContainerInfo::from_inspect("worker", response).unwrap()
        else {
            panic!("expected running process with its previous exit time")
        };
        assert_eq!(previous_exit.timestamp_subsec_nanos(), 853173606);
        assert!(previous_exit < run.started_at);
    }

    #[test]
    fn unidentifiable_running_container_cannot_supply_evidence() {
        let zero = "0001-01-01T00:00:00Z";
        assert!(inspect(Some("abc"), true, Some(zero)).is_err());
        assert!(inspect(Some("abc"), true, None).is_err());
        assert!(inspect(Some("abc"), true, Some("invalid")).is_err());
        assert!(inspect(None, true, Some("2026-12-02T12:34:56Z")).is_err());
        assert!(matches!(
            inspect(Some("abc"), false, Some(zero)).unwrap(),
            ContainerInfo::Exited {
                run: None,
                exit_code: 0,
                ..
            }
        ));
    }
}
