//! The container runtime gantry supervises. Everything the engine asks of
//! Docker goes through [`DockerClient`]: inspect, start, stop, logs and
//! lifecycle events. The Docker Engine implementation lives in `engine`;
//! tests substitute the scripted runtime in `fake`.

mod engine;
#[cfg(test)]
pub mod fake;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use futures::stream::BoxStream;

use crate::error::Result;

/// Timestamped log records, each `<RFC 3339 time> <message>\n`. A chunk can
/// hold several records. The error text describes a failed or broken read.
pub type LogStream = BoxStream<'static, std::result::Result<Vec<u8>, String>>;

/// Container lifecycle changes. The error text describes a broken stream.
pub type EventStream = BoxStream<'static, std::result::Result<ContainerEvent, String>>;

/// The operations the engine needs from a container runtime.
pub trait ContainerRuntime: Send + Sync {
    /// Inspect a container by name or ID; `None` if it does not exist.
    fn inspect<'a>(&'a self, container: &'a str) -> BoxFuture<'a, Result<Option<ContainerInfo>>>;

    /// Start a container by name or ID.
    fn start<'a>(&'a self, container: &'a str) -> BoxFuture<'a, Result<()>>;

    /// Stop a container by name or ID, waiting for its process to exit.
    fn stop<'a>(&'a self, container: &'a str) -> BoxFuture<'a, Result<()>>;

    /// Stdout and stderr records of every run of this container since the
    /// whole second containing `since`; callers filter exact times. With
    /// `follow` the stream continues until the running process exits.
    fn logs(&self, container: &str, since: DateTime<Utc>, follow: bool) -> LogStream;

    /// Container start, exit, removal, pause and rename events since a Unix
    /// time in seconds, then live ones.
    fn events(&self, since: i64) -> EventStream;
}

/// A container that started, exited, was removed, paused or renamed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerEvent {
    pub id: Option<String>,
    /// Its current name and, after a rename, its previous one.
    pub names: Vec<String>,
}

#[derive(Clone)]
pub struct DockerClient {
    runtime: Arc<dyn ContainerRuntime>,
}

impl DockerClient {
    /// Connect to the local Docker Engine.
    pub fn connect() -> Result<Self> {
        Ok(Self::new(Arc::new(engine::DockerEngine::connect()?)))
    }

    pub fn new(runtime: Arc<dyn ContainerRuntime>) -> Self {
        Self { runtime }
    }

    /// Dummy client for tests that don't call Docker. Panics with a clear
    /// message if any Docker method is called.
    #[cfg(test)]
    pub fn dummy() -> Self {
        Self::new(Arc::new(Unconnected))
    }

    /// A Docker Engine client for an HTTP endpoint, such as a test server.
    #[cfg(test)]
    pub(crate) fn over_http(address: &str) -> Self {
        Self::new(Arc::new(engine::DockerEngine::over_http(address)))
    }

    pub async fn start_container(&self, name: &str) -> Result<()> {
        self.runtime.start(name).await
    }

    pub async fn stop_container(&self, name: &str) -> Result<()> {
        self.runtime.stop(name).await
    }

    pub async fn inspect_container(&self, name: &str) -> Result<Option<ContainerInfo>> {
        self.runtime.inspect(name).await
    }

    pub fn logs(&self, container: &str, since: DateTime<Utc>, follow: bool) -> LogStream {
        self.runtime.logs(container, since, follow)
    }

    pub fn events(&self, since: i64) -> EventStream {
        self.runtime.events(since)
    }
}

#[cfg(test)]
struct Unconnected;

#[cfg(test)]
impl ContainerRuntime for Unconnected {
    fn inspect<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Option<ContainerInfo>>> {
        unconnected()
    }
    fn start<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<()>> {
        unconnected()
    }
    fn stop<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<()>> {
        unconnected()
    }
    fn logs(&self, _: &str, _: DateTime<Utc>, _: bool) -> LogStream {
        unconnected()
    }
    fn events(&self, _: i64) -> EventStream {
        unconnected()
    }
}

#[cfg(test)]
fn unconnected() -> ! {
    panic!("DockerClient::dummy() does not support Docker operations")
}

/// Docker keeps the container ID across restarts. StartedAt distinguishes
/// consecutive processes in that container, even within the same second.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRun {
    pub id: String,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum ContainerInfo {
    Running {
        run: ContainerRun,
        finished_at: Option<DateTime<Utc>>,
    },
    Exited {
        id: String,
        run: Option<ContainerRun>,
        exit_code: i64,
        finished_at: Option<DateTime<Utc>>,
    },
    Unavailable {
        run: Option<ContainerRun>,
        status: &'static str,
    },
}

impl ContainerInfo {
    pub fn unavailable_status(&self) -> Option<&'static str> {
        match self {
            Self::Unavailable { status, .. } => Some(status),
            _ => None,
        }
    }
}
