//! A scripted container runtime for in-process tests.
//!
//! Containers are addressed by name or ID, as with Docker. Each start begins
//! a new run with a later `started_at`. Logs belong to the container and span
//! its runs; following them ends when the followed process exits. Lifecycle
//! events are replayed from `since` and then delivered live. Every timestamp
//! comes from one strictly increasing clock close to the wall clock, because
//! the engine compares runtime times with its own `Utc::now()`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt, stream};
use indexmap::IndexMap;
use tokio::sync::{broadcast, watch};

use super::{
    ContainerEvent, ContainerInfo, ContainerRun, ContainerRuntime, DockerClient, EventStream,
    LogStream,
};
use crate::error::{GantryError, Result};

/// What a container's process does after each start, in order.
#[derive(Debug, Clone)]
pub enum Step {
    /// Write one line to its output.
    Log(String),
    /// Pause before the next step.
    Wait(Duration),
    /// Exit with this code.
    Exit(i64),
}

impl Step {
    pub fn log(line: &str) -> Self {
        Self::Log(line.into())
    }

    pub fn wait_ms(ms: u64) -> Self {
        Self::Wait(Duration::from_millis(ms))
    }
}

/// A start or stop the engine requested through its client.
#[derive(Debug, Clone)]
pub struct Call {
    pub action: &'static str,
    /// The container's name, whether the engine addressed it by name or ID.
    pub container: String,
    pub at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct FakeRuntime {
    shared: Arc<Shared>,
}

struct Shared {
    world: Mutex<World>,
    /// Bumped on every change; wakes log followers.
    changed: watch::Sender<u64>,
    events: broadcast::Sender<ContainerEvent>,
}

#[derive(Default)]
struct World {
    containers: IndexMap<String, Container>,
    scripts: HashMap<String, Vec<Step>>,
    start_errors: HashMap<String, String>,
    start_delays: HashMap<String, Duration>,
    next_id: u64,
    clock: Option<DateTime<Utc>>,
    calls: Vec<Call>,
    history: Vec<(DateTime<Utc>, ContainerEvent)>,
}

struct Container {
    id: String,
    process: Process,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    logs: Vec<(DateTime<Utc>, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Process {
    Created,
    Running,
    Exited(i64),
}

impl Container {
    /// The current process, identified by its start time.
    fn running_since(&self) -> Option<DateTime<Utc>> {
        self.started_at.filter(|_| self.process == Process::Running)
    }
}

impl Default for FakeRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeRuntime {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                world: Mutex::default(),
                changed: watch::channel(0).0,
                events: broadcast::channel(1024).0,
            }),
        }
    }

    pub fn client(&self) -> DockerClient {
        DockerClient::new(Arc::new(self.clone()))
    }

    /// Create a container that has never started, as `docker compose up
    /// --no-start` does, and return its ID.
    pub fn create(&self, name: &str) -> String {
        let mut world = self.shared.lock();
        world.create(name)
    }

    /// The steps every later start of this container performs.
    pub fn on_start(&self, name: &str, steps: impl IntoIterator<Item = Step>) {
        let mut world = self.shared.lock();
        world
            .scripts
            .insert(name.into(), steps.into_iter().collect());
    }

    /// Make every later start of this container fail with this error.
    pub fn fail_start(&self, name: &str, error: &str) {
        let mut world = self.shared.lock();
        world.start_errors.insert(name.into(), error.into());
    }

    /// Start a container outside gantry and return the new run.
    pub fn start(&self, name: &str) -> ContainerRun {
        self.shared.start(name, None).unwrap();
        self.run(name).expect("the container started")
    }

    /// Docker takes `delay` to start this container.
    pub fn delay_start(&self, name: &str, delay: Duration) {
        let mut world = self.shared.lock();
        world.start_delays.insert(name.into(), delay);
    }

    /// Stop a running container outside gantry, as `docker stop` does.
    pub fn stop(&self, name: &str) {
        self.shared.exit(name, 0);
    }

    /// The running process exits by itself.
    pub fn exit(&self, name: &str, code: i64) {
        self.shared.exit(name, code);
    }

    /// Restart a container outside gantry and return the new run.
    pub fn restart(&self, name: &str) -> ContainerRun {
        self.stop(name);
        self.start(name)
    }

    /// Recreate a container as `docker compose up --no-start` does after a
    /// rebuild: the old one stops and is removed, and a new one is created
    /// under the same name. Returns the new ID.
    pub fn replace(&self, name: &str) -> String {
        self.shared.exit(name, 0);
        let mut world = self.shared.lock();
        let at = world.now();
        let old = world
            .containers
            .shift_remove(name)
            .expect("container exists");
        self.shared.publish(&mut world, at, &old.id, name);
        let id = world.create(name);
        drop(world);
        self.shared.notify();
        id
    }

    /// Write a line to a container's output now.
    pub fn log(&self, name: &str, line: &str) {
        let mut world = self.shared.lock();
        world.log(name, line);
        drop(world);
        self.shared.notify();
    }

    /// The running process of this container, if any.
    pub fn run(&self, name: &str) -> Option<ContainerRun> {
        let world = self.shared.lock();
        let container = world.containers.get(name)?;
        let started_at = container.running_since()?;
        Some(ContainerRun {
            id: container.id.clone(),
            started_at,
        })
    }

    /// Every start and stop the engine requested, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.shared.lock().calls.clone()
    }

    /// Names of the containers the engine started, in order.
    pub fn started(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|call| call.action == "start")
            .map(|call| call.container)
            .collect()
    }

    /// When a line first appeared in this container's output.
    pub fn logged_at(&self, name: &str, line: &str) -> Option<DateTime<Utc>> {
        let world = self.shared.lock();
        let container = world.containers.get(name)?;
        container
            .logs
            .iter()
            .find(|(_, text)| text == line)
            .map(|(at, _)| *at)
    }
}

impl World {
    /// A strictly increasing clock that follows the wall clock.
    fn now(&mut self) -> DateTime<Utc> {
        let now = Utc::now();
        let next = match self.clock {
            Some(last) if last >= now => last + chrono::Duration::nanoseconds(1),
            _ => now,
        };
        self.clock = Some(next);
        next
    }

    fn create(&mut self, name: &str) -> String {
        self.next_id += 1;
        let id = format!("{:012x}", self.next_id);
        let container = Container {
            id: id.clone(),
            process: Process::Created,
            started_at: None,
            finished_at: None,
            logs: Vec::new(),
        };
        assert!(
            self.containers.insert(name.into(), container).is_none(),
            "container {name} already exists"
        );
        id
    }

    /// Docker addresses a container by name or ID.
    fn resolve(&self, key: &str) -> Option<String> {
        if self.containers.contains_key(key) {
            return Some(key.into());
        }
        self.containers
            .iter()
            .find(|(_, container)| container.id == key)
            .map(|(name, _)| name.clone())
    }

    fn log(&mut self, name: &str, line: &str) {
        let at = self.now();
        let container = self.containers.get_mut(name).expect("container exists");
        container.logs.push((at, line.into()));
    }

    fn info(&self, name: &str) -> ContainerInfo {
        let container = &self.containers[name];
        let run = container.started_at.map(|started_at| ContainerRun {
            id: container.id.clone(),
            started_at,
        });
        match container.process {
            Process::Running => ContainerInfo::Running {
                run: run.unwrap(),
                finished_at: container.finished_at,
            },
            Process::Created => ContainerInfo::Exited {
                id: container.id.clone(),
                run: None,
                exit_code: 0,
                finished_at: None,
            },
            Process::Exited(exit_code) => ContainerInfo::Exited {
                id: container.id.clone(),
                run,
                exit_code,
                finished_at: container.finished_at,
            },
        }
    }
}

fn no_such_container(key: &str) -> String {
    format!("Docker responded with status code 404: No such container: {key}")
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    fn notify(&self) {
        self.changed.send_modify(|version| *version += 1);
    }

    /// Record a lifecycle event for replay and deliver it live.
    fn publish(&self, world: &mut World, at: DateTime<Utc>, id: &str, name: &str) {
        let event = ContainerEvent {
            id: Some(id.into()),
            names: vec![name.into()],
        };
        world.history.push((at, event.clone()));
        let _ = self.events.send(event);
    }

    fn record(&self, world: &mut World, action: &'static str, key: &str) -> Result<String> {
        let name = world
            .resolve(key)
            .ok_or_else(|| GantryError::Docker(no_such_container(key)))?;
        world.calls.push(Call {
            action,
            container: name.clone(),
            at: Utc::now(),
        });
        Ok(name)
    }

    /// Start a container. `requested` records a call made by the engine.
    fn start(self: &Arc<Self>, key: &str, requested: Option<&'static str>) -> Result<()> {
        let mut world = self.lock();
        let name = match requested {
            Some(action) => self.record(&mut world, action, key)?,
            None => world.resolve(key).expect("container exists"),
        };
        if let Some(error) = world.start_errors.get(&name) {
            return Err(GantryError::Docker(error.clone()));
        }
        if world.containers[&name].process == Process::Running {
            return Ok(());
        }
        let started_at = world.now();
        let container = &mut world.containers[&name];
        container.process = Process::Running;
        container.started_at = Some(started_at);
        let id = container.id.clone();
        self.publish(&mut world, started_at, &id, &name);
        let script = world.scripts.get(&name).cloned().unwrap_or_default();
        let rest = self.play(&mut world, &name, script.into());
        drop(world);
        self.notify();
        if !rest.is_empty() {
            tokio::spawn(Arc::clone(self).finish_script(name, started_at, rest));
        }
        Ok(())
    }

    /// Perform steps up to the next wait and return the remainder.
    fn play(&self, world: &mut World, name: &str, mut steps: VecDeque<Step>) -> VecDeque<Step> {
        while let Some(step) = steps.front() {
            match step {
                Step::Wait(_) => break,
                Step::Log(line) => world.log(name, line),
                Step::Exit(code) => {
                    self.exit_locked(world, name, *code);
                    steps.clear();
                    break;
                }
            }
            steps.pop_front();
        }
        steps
    }

    /// The rest of a process's script runs while that process does.
    async fn finish_script(
        self: Arc<Self>,
        name: String,
        run: DateTime<Utc>,
        mut steps: VecDeque<Step>,
    ) {
        while let Some(Step::Wait(pause)) = steps.pop_front() {
            tokio::time::sleep(pause).await;
            let mut world = self.lock();
            let current = world
                .containers
                .get(&name)
                .and_then(Container::running_since);
            if current != Some(run) {
                return;
            }
            steps = self.play(&mut world, &name, steps);
            drop(world);
            self.notify();
        }
    }

    fn exit(&self, name: &str, code: i64) {
        let mut world = self.lock();
        self.exit_locked(&mut world, name, code);
        drop(world);
        self.notify();
    }

    fn exit_locked(&self, world: &mut World, name: &str, code: i64) {
        let at = world.now();
        let container = world.containers.get_mut(name).expect("container exists");
        if container.process != Process::Running {
            return;
        }
        container.process = Process::Exited(code);
        container.finished_at = Some(at);
        let id = container.id.clone();
        self.publish(world, at, &id, name);
    }

    fn stop(&self, key: &str) -> Result<()> {
        let mut world = self.lock();
        let name = self.record(&mut world, "stop", key)?;
        self.exit_locked(&mut world, &name, 0);
        drop(world);
        self.notify();
        Ok(())
    }

    fn inspect(&self, key: &str) -> Option<ContainerInfo> {
        let world = self.lock();
        let name = world.resolve(key)?;
        Some(world.info(&name))
    }
}

impl ContainerRuntime for FakeRuntime {
    fn inspect<'a>(&'a self, container: &'a str) -> BoxFuture<'a, Result<Option<ContainerInfo>>> {
        async move {
            // Docker answers later than it is asked; let other tasks interleave.
            tokio::task::yield_now().await;
            Ok(self.shared.inspect(container))
        }
        .boxed()
    }

    fn start<'a>(&'a self, container: &'a str) -> BoxFuture<'a, Result<()>> {
        let shared = Arc::clone(&self.shared);
        let container = container.to_owned();
        // Docker carries a start through even if its caller stops waiting.
        let start = tokio::spawn(async move {
            tokio::task::yield_now().await;
            let delay = {
                let world = shared.lock();
                let name = world.resolve(&container);
                name.and_then(|name| world.start_delays.get(&name).copied())
            };
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            shared.start(&container, Some("start"))
        });
        async move { start.await.expect("the fake start does not panic") }.boxed()
    }

    fn stop<'a>(&'a self, container: &'a str) -> BoxFuture<'a, Result<()>> {
        async move {
            tokio::task::yield_now().await;
            self.shared.stop(container)?;
            // Docker publishes the exit before it answers the stop.
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(())
        }
        .boxed()
    }

    fn logs(&self, container: &str, since: DateTime<Utc>, follow: bool) -> LogStream {
        let reader = LogReader {
            shared: Arc::clone(&self.shared),
            changes: self.shared.changed.subscribe(),
            container: container.into(),
            // Docker's `since` has whole-second precision.
            since: since.timestamp(),
            follow,
            following: None,
            cursor: 0,
            pending: VecDeque::new(),
            done: false,
        };
        stream::unfold(reader, LogReader::next).boxed()
    }

    fn events(&self, since: i64) -> EventStream {
        let (replay, live) = {
            let world = self.shared.lock();
            // Subscribe under the lock that publishing takes: no gap, no repeat.
            let live = self.shared.events.subscribe();
            let replay: Vec<_> = world
                .history
                .iter()
                .filter(|(at, _)| at.timestamp() >= since)
                .map(|(_, event)| Ok(event.clone()))
                .collect();
            (replay, live)
        };
        let live = stream::unfold(live, |mut live| async move {
            match live.recv().await {
                Ok(event) => Some((Ok(event), live)),
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    Some((Err(format!("missed {missed} events")), live))
                }
                Err(broadcast::error::RecvError::Closed) => None,
            }
        });
        stream::iter(replay).chain(live).boxed()
    }
}

struct LogReader {
    shared: Arc<Shared>,
    changes: watch::Receiver<u64>,
    container: String,
    since: i64,
    follow: bool,
    /// The process a follow is attached to; `Some(None)` if none was running.
    following: Option<Option<DateTime<Utc>>>,
    cursor: usize,
    pending: VecDeque<std::result::Result<Vec<u8>, String>>,
    done: bool,
}

impl LogReader {
    /// One record per item, as Docker frames them.
    async fn next(mut self) -> Option<(std::result::Result<Vec<u8>, String>, Self)> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Some((item, self));
            }
            if self.done {
                return None;
            }
            self.changes.borrow_and_update();
            self.read();
            if self.pending.is_empty() && !self.done && self.changes.changed().await.is_err() {
                self.done = true;
            }
        }
    }

    fn read(&mut self) {
        let world = self.shared.lock();
        let Some(name) = world.resolve(&self.container) else {
            self.pending
                .push_back(Err(no_such_container(&self.container)));
            self.done = true;
            return;
        };
        let container = &world.containers[&name];
        for (at, line) in &container.logs[self.cursor..] {
            if at.timestamp() >= self.since {
                let stamp = at.to_rfc3339_opts(SecondsFormat::Nanos, true);
                self.pending
                    .push_back(Ok(format!("{stamp} {line}\n").into_bytes()));
            }
        }
        self.cursor = container.logs.len();
        let running = container.running_since();
        let following = *self.following.get_or_insert(running);
        if !self.follow || following.is_none() || running != following {
            self.done = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn lines(stream: LogStream) -> Vec<String> {
        stream
            .map(|item| String::from_utf8(item.unwrap()).unwrap())
            .map(|record| record.split_once(' ').unwrap().1.trim_end().to_owned())
            .collect()
            .await
    }

    #[tokio::test]
    async fn runs_logs_and_exits_follow_docker() {
        let fake = FakeRuntime::new();
        let id = fake.create("db");
        let client = fake.client();
        assert!(matches!(
            client.inspect_container("db").await.unwrap(),
            Some(ContainerInfo::Exited { run: None, .. })
        ));
        fake.on_start(
            "db",
            [Step::log("booting"), Step::wait_ms(20), Step::log("ready")],
        );
        client.start_container(&id).await.unwrap();
        let first = fake.run("db").unwrap();
        let follow = client.logs(&first.id, first.started_at, true);
        let reader = tokio::spawn(lines(follow));
        while fake.logged_at("db", "ready").is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        fake.exit("db", 3);
        assert_eq!(reader.await.unwrap(), ["booting", "ready"]);
        let Some(ContainerInfo::Exited {
            run: Some(run),
            exit_code: 3,
            finished_at: Some(finished),
            ..
        }) = client.inspect_container("db").await.unwrap()
        else {
            panic!("expected an exited run");
        };
        assert_eq!(run, first);
        let second = fake.start("db");
        assert_eq!(second.id, first.id);
        assert!(second.started_at > finished && finished > first.started_at);
        assert_eq!(
            lines(client.logs(&id, first.started_at, false)).await,
            ["booting", "ready", "booting"],
            "history spans runs from the whole second of `since`"
        );
        assert_eq!(fake.started(), ["db"]);
    }

    #[tokio::test]
    async fn replacement_ends_the_old_container_and_publishes_events() {
        let fake = FakeRuntime::new();
        let old = fake.create("db");
        fake.start("db");
        let client = fake.client();
        let mut events = client.events(0);
        let new = fake.replace("db");
        assert_ne!(old, new);
        for expected in [&old, &old, &old] {
            let event = events.next().await.unwrap().unwrap();
            assert_eq!(event.id.as_deref(), Some(expected.as_str()));
            assert_eq!(event.names, ["db"]);
        }
        let error = lines_or_error(client.logs(&old, Utc::now(), false)).await;
        assert!(error.contains("No such container"), "{error}");
        assert!(client.start_container(&old).await.is_err());
    }

    async fn lines_or_error(mut stream: LogStream) -> String {
        stream.next().await.unwrap().unwrap_err()
    }
}
