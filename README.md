# Gantry

Gantry starts the services of a Docker Compose test environment in dependency order, tells you when they are actually ready, and watches them while your tests run. Readiness comes from probes you declare: a TCP port that accepts connections, or a line in a container's log. When something is not ready, Gantry says why, down to the failing probe. A live graph in the browser shows the same picture, and every operation is also an HTTP call.

![The Gantry UI: services with their probes, and the targets that need them, in a dependency graph between the service list and the event stream](docs/ui.png)

## Quick start

The demo stack needs Docker with Compose, and [`uv`](https://docs.astral.sh/uv/) for the test runner.

```bash
git clone https://github.com/chaoyi/gantry
cd gantry/tests/fixtures/demo
docker compose build
docker compose up --no-start && docker compose start gantry
../../../scripts/gantry-test app --converge --timeout 120 -- docker compose exec -T redis redis-cli ping
```

The build compiles Gantry from the checkout, so the first one takes a few minutes. Compose creates every container, but only Gantry starts. `gantry-test` asks Gantry to converge the `app` target: Gantry starts Postgres and Redis, waits for their probes, then starts the services that wait on them. Once the target is green, the runner starts `redis-cli ping` and watches the target while it runs. The command's output, `PONG`, goes to stderr; the verdict `{"target":"app","event":"finished","result":"ok"}` goes to stdout.

Open http://localhost:9090 for the live graph. Right-click a service to start, stop, restart or check it; the demo includes services that crash and recover so you can watch the states change. `docker compose down` removes the stack.

## Use it in your project

**1. Add Gantry to your `docker-compose.yml`.** Your services need no `depends_on` or `healthcheck`; Gantry takes over both.

```yaml
services:
  gantry:
    image: ghcr.io/chaoyi/gantry:latest
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - ./gantry.yaml:/etc/gantry/config.yaml:ro
    ports:
      - "127.0.0.1:9090:9090"
  db:
    image: postgres:16-alpine
  app:
    build: ./app
```

**2. Describe readiness in `gantry.yaml`.** `container` is the name Docker shows for the service's container (`docker compose ps`).

```yaml
services:
  db:
    container: myapp-db-1
    probes:
      port:
        probe: { type: tcp, port: 5432, timeout: 15s }
      accepting:
        probe: { type: log, success: "ready to accept connections", timeout: 30s }
        depends_on: [db.port]
  app:
    container: myapp-app-1
    start_after: [db.ready]        # start app once db is ready
    probes:
      http:
        probe: { type: tcp, port: 8080 }
        depends_on: [db.ready]     # app is not ready while db is not

targets:
  integration:
    probes: [app.ready]
```

Each service gets a `ready` probe that passes when all its other probes pass, so `db.ready` and `app.ready` exist without being written.

**3. Start Gantry and run a test.**

```bash
docker compose up --no-start && docker compose start gantry
gantry-test integration --converge -- ./run-integration-tests.sh
```

`gantry-test` is the single-file script [`scripts/gantry-test`](scripts/gantry-test). With `uv` installed it runs as is: `curl -fsSLO https://raw.githubusercontent.com/chaoyi/gantry/master/scripts/gantry-test && chmod +x gantry-test`. Without `uv`, run it with Python 3.9+ and `websocket-client`. Without the runner, converge with `curl -fsS -X POST 'http://localhost:9090/api/converge/target/integration?timeout=60'` and check that `result` is `ok`.

Gantry reaches Docker through the mounted socket, or through `DOCKER_HOST` when it names a `unix://`, `tcp://` or `http://` endpoint; TLS endpoints are not supported. Read [Security](#security) before publishing its port beyond the local machine.

## Concepts

### Probes

A probe checks one thing about a running container:

- **tcp** opens a new connection to `host:port`; `host` defaults to the service's name, which Compose resolves on its network. While a service starts, the probe retries with backoff until the port accepts connections. A reprobe makes a single attempt.
- **log** matches a `success` regex and an optional `failure` regex against the container's log. The latest matching line of the container's current run decides the result. While a service starts, the probe can wait for a new line. A startup milestone in the log says nothing about later health, so pair it with a TCP probe when the service must keep accepting connections.
- **meta** has no check of its own. It passes when every probe in its `depends_on` passes.

`timeout` bounds how long a probe waits while its service starts.

By default every probe counts toward its service's readiness: the generated `ready` probe, the service's state, and the probes that start, restart and reprobe of a whole service check. Set `readiness: false` on a probe that marks an event rather than readiness, such as a job's completion, and select it from a target when a test needs it. To choose what readiness means yourself, define `ready` explicitly, for example as a `meta` probe.

### Startup order and health

Two lists connect probes across services, and they usually name the same probes:

- **`start_after`** decides when a container starts: Gantry starts it once every listed probe passes. After that, the startup dependency no longer matters to it. If the dependency later exits, the service's own probes decide whether it is still ready.
- **`depends_on`** propagates health: when a dependency turns red, its dependents turn red too, even if their own checks would still pass.

### Targets

A target names the probes a test needs. Its `depends_on` lists other targets; converging it also brings those to green, and it shows red while one of them is red.

### Converge and reprobe

**Converge** brings a target to green. Gantry checks the target's probes and their health dependencies. Each required container that is down when the request begins is started once, after its `start_after` probes pass; independent services start in parallel, and a passing gate releases its dependents immediately. Running services are reused, and their required probes are checked afresh.

One deadline covers the whole request (`?timeout=N` seconds, default 60). A failed check, a container exit during the request or the deadline returns `"result": "failed"` with the available cause, and leaves the containers and their logs in place for debugging. A start that Docker has not confirmed by the end of the request is listed in `start_errors`; Docker may still complete it, and the event stream and `/api/status` show the container once it runs. Converge never restarts a running service: choose **Restart** or call the restart endpoint to cycle one.

**Reprobe** checks a service or a target and its health dependencies without starting anything. **Reprobe All** checks every running service and its dependencies. Reading the graph or the status returns the most recent observations; when a container exits or starts a new run, Docker's lifecycle events invalidate the observations of the old run.

### States

| Level | States | Meaning |
|-------|--------|---------|
| Probe | green, red, probing, pending, stopped | one check: `probing` while being checked, `pending` when due but not running yet, `stopped` when its container is not running |
| Service | green, red, stopped | is this service ready? `stopped` means not running and not needed; a stopped service that a running service or an active target needs is `red` |
| Target | green, red, inactive | is everything the test needs ready? `inactive` until first converged or reprobed |

A red service carries a reason: `stopped`, `crashed`, `probe failed`, `waiting for {service}` or `probes pending`. A red target names its root causes, found by following the probe dependencies, for example `service redis stopped`, `probe db.port failed` or `target infra red`.

`GET /api/status` reports `healthy: true` while no service and no target is red; stopped services and inactive targets do not count. A running service stays red until all of its readiness probes have passed. A target that names only some of a service's probes therefore leaves that service `probes pending` and the status unhealthy: reprobe the service, or let the target name the service's `ready` probe, which covers all of them. `GET /api/graph` reports `status` as `healthy` or `degraded` by the same rule.

## Testing with `gantry-test`

`gantry-test TARGET [options] -- COMMAND` runs a local command while Gantry watches the target. Before the command starts, the runner checks that the target's containers are running and its readiness probes pass. While the command runs, it follows the `failure` patterns of the target's log probes and checks each required container's process and TCP ports once per second, and once more when the command finishes. Log lines count through the end of the test, as far as Docker has received them. A failure line fails the watch even if the next line reports recovery, and an outage that falls entirely between two TCP checks can go unnoticed.

| Option | Meaning |
|--------|---------|
| `--converge [TARGET]` | First converge the watched target, or `TARGET`, waiting for a Gantry that is still starting. Runs no command when that fails. |
| `--timeout SECONDS` | Deadline for the test (default 60); `--converge` gets the same amount separately. |
| `--expect SERVICE.PROBE` | Also wait for a fresh match of this log probe, which must be in the target or its health dependencies. |
| `--contains LITERAL` | With `--expect`, only lines containing this text count, for both success and failure. |
| `--url URL` | Gantry's address (default `$GANTRY_URL`, else `http://localhost:9090`). |

The command's output goes to stderr and one JSON verdict to stdout. The exit status is 0 when the command, any expected match and the final checks all pass; 1 when the watch fails, with the cause and, when there is one, the matching log line; 124 when the deadline expires; the command's own status when the command fails; and 128+N after signal N.

### Testing a change

In an existing Compose project, rebuild the services a change affects, recreate their containers, and run the test with `--converge`:

```bash
set -euo pipefail
docker compose build worker
docker compose up --no-start --no-deps worker
gantry-test workers --converge --timeout 60 -- python3 tests/smoke.py
```

Compose replaces a container only when its image or configuration changed; add `--force-recreate` to replace an unchanged one. Converge then starts the new container once and checks its probes against its own log lines.

### Waiting for an asynchronous job

Give the job's completion message its own log probe, marked `readiness: false` so the worker is ready before its first job, and a target that selects it:

```yaml
services:
  worker:
    container: myapp-worker-1
    probes:
      ready:
        probe: { type: tcp, port: 8080 }
      job:
        readiness: false
        probe: { type: log, success: '^job completed ', failure: '^job failed ' }
targets:
  workers: { probes: [worker.ready] }
  worker-job: { probes: [worker.ready, worker.job] }
```

Converge `workers`, then run the submitter under the `worker-job` watch, accepting only this job's marker:

```bash
job_id=$(python3 -c 'import uuid; print(uuid.uuid4().hex)')
gantry-test worker-job --converge workers --timeout 45 \
  --expect worker.job --contains "[job=$job_id]" -- ./tests/submit-job "$job_id"
```

`--expect` ignores the probe's earlier log lines and accepts only matches from the watched container run after the watch is armed, so an earlier job cannot satisfy it. A matching failure line, or any other health failure, still fails the watch after the marker appears. Patterns must match the worker's actual output, including any JSON wrapping or timestamp prefix.

## Configuration reference

Gantry reads `/etc/gantry/config.yaml` and listens on port 9090; `--config PATH` and `--port N` change them, and `RUST_LOG` sets the log level (default `gantry=info`). Unknown keys are errors. Durations are whole numbers with `ms`, `s` or `m`, such as `500ms`, `15s` or `2m`. Probe references have the form `service.probe`.

| Key | Meaning |
|-----|---------|
| `services.NAME.container` | Docker container name. Required. |
| `services.NAME.start_after` | Probes that must pass before Gantry starts this container. |
| `services.NAME.probes.PROBE.probe` | The check: `{type: tcp, port, host?, timeout?}`, `{type: log, success, failure?, timeout?}` or `{type: meta}`. |
| `services.NAME.probes.PROBE.depends_on` | Probes whose failure turns this probe red. |
| `services.NAME.probes.PROBE.readiness` | Whether the probe counts toward the service's readiness (default `true`; `ready` itself must keep `true`). |
| `targets.NAME.probes` | Probes the target requires. |
| `targets.NAME.depends_on` | Other targets that converge with this one. |
| `defaults.tcp_probe_timeout` | TCP probe timeout when the probe sets none (default `10s`). |
| `defaults.log_probe_timeout` | Log probe timeout when the probe sets none (default `30s`). |
| `defaults.probe_backoff` | Retry interval of TCP probes while a service starts: `{initial: 100ms, max: 5s, multiplier: 2}` by default. |

Gantry checks references and rejects dependency cycles at startup.

## HTTP API

`GET /api` describes the interface, with the configured service and target names.

```
GET  /api/status                      Health summary: states and reasons
GET  /api/service/:name               Service detail: probes, errors, logs, dependencies
GET  /api/target/:name                Target detail: root causes, service states
GET  /api/graph                       Full topology with probe-level detail

POST /api/converge/target/:name       Bring a target to green
POST /api/start/service/:name         Start and probe a service
POST /api/stop/service/:name          Stop a service; its dependents turn red
POST /api/restart/service/:name       Stop, start and probe a service
POST /api/reprobe/service/:name       Check a service's probes again
POST /api/reprobe/target/:name        Check a target's probes again
POST /api/reprobe/all                 Check running services and their dependencies
POST /api/message                     Post {"text": ...} (at most 4096 bytes) to the event stream

WS   /api/ws                          Live events, starting with a snapshot and recent history
WS   /api/watch/target/:name          Watch a target during a test (what gantry-test uses)
```

Gantry runs one control operation at a time and answers HTTP 409 while one is running. An operation runs to completion even if its client disconnects. Reads and watches can run alongside each other and alongside an operation. Start, restart, converge, reprobe and watch take `?timeout=N` in whole seconds (default 60); 0 or anything but a whole number is HTTP 400. Operations answer with the same JSON shape whether they succeed or fail, with `"result": "ok"` or `"failed"`. Other errors have an `error` message in a JSON body: 404 for an unknown service or target, 400 for an invalid request.

On connect, `/api/ws` sends `{"type": "snapshot", "services", "targets", "current_op", "current_op_since", "events"}`. `current_op` names the operation running at the end of `events`, or is `null`; its completion arrives as a later event, and `current_op_since` is its start in Unix milliseconds. `events` holds up to the 500 most recent events, oldest first. Each later message is one event, `{category, level, entity, summary, detail?, ts, data}`, continuing exactly where `events` ends. A client that falls behind receives a fresh snapshot, which replaces its state and history.

A direct client of `/api/watch/target/:name` waits for `armed` before starting its test. With `?expect=service.probe` and optionally `&contains=literal`, a `matched` message reports the fresh line. The client sends `{"action": "finish"}` after the test succeeds and any expected match has arrived. The final `finished` message reports `ok`, `failed` or `timeout`; a target that is not ready at the start returns `finished` before `armed`.

## Security

Gantry has no authentication: anyone who can reach its port can start and stop the configured containers. The examples, and the Compose file `gantry-cue` generates, publish it as `"127.0.0.1:9090:9090"`, which keeps it to the local machine; reach it from elsewhere through an SSH tunnel. `"9090:9090"` would publish it on every interface.

Because a web page could otherwise drive it, Gantry refuses a POST or WebSocket upgrade from another site with HTTP 403: a request that carries an `Origin` header must name the same host and port as its `Host` header. The bundled UI passes, as do clients that send no `Origin`, such as curl, and `gantry-test`, whose `Origin` names the address it connects to. A reverse proxy in front of Gantry must forward the browser's `Host`. The check does not stop DNS rebinding, where a hostile page's own hostname resolves to Gantry's address, a loopback one included, and so appears in both headers.

## Generating configs with CUE

For larger setups, `gantry-cue` generates both `docker-compose.yml` and `gantry.yaml` from [CUE](https://cuelang.org/) definitions. [`samples/`](samples/) is a working example with reusable service templates, shared configuration, templated file names, a named volume and a `readiness: false` event probe.

```bash
go install cuelang.org/go/cmd/cue@v0.16.0
cd samples
just generate        # vendor the schema, build gantry-cue, write output/demo
cd output/demo && docker compose build && docker compose up --no-start && docker compose start gantry
```

Setups import the schema as `github.com/chaoyi/gantry`. The samples resolve that import by vendoring: `just vendor` copies [`cue/gantry.cue`](cue/gantry.cue) to `cue.mod/pkg/github.com/chaoyi/gantry/`. Do the same in your own CUE module and run `gantry-cue setups/<name>`, with a binary from `cargo build -p gantry-cue` or the `gantry-cue` asset of the rolling [`latest` release](https://github.com/chaoyi/gantry/releases/tag/latest).

Build contexts and file sources are relative to the module root: the setup directory or its nearest ancestor that contains `cue.mod`. The output goes to `output/<name>` there and replaces the previous output only when generation succeeds; Ctrl-C or SIGTERM keeps the previous output and removes the partial one. Each build context is copied without `.cue` files, template sources, `.git` or the generator's own `output/`. Symlinks are followed, except a directory link back into a directory being copied. Setup and service names must match `^[a-z0-9][a-z0-9_-]*$`, the service name `gantry` is reserved for the supervisor, and file destinations and Dockerfile paths must stay inside their directory. Before writing, `gantry-cue` checks the generated `gantry.yaml` with Gantry's own parser and dependency checks.

`ports` keep their Compose meaning: `"5432"` publishes on an ephemeral host port. Gantry probes services over the Compose network, so readiness needs no published ports.

## Development

`just test` runs the Rust unit tests and `just check` the formatting, lints and CUE checks. The Python suite in `tests/` needs Docker, `uv` and `just`; arguments after a recipe go to pytest.

```bash
just e2e                    # build gantry:e2e from this checkout, then run every test
just e2e-run -x -k watch    # rerun against that image without rebuilding it
just test-py-unit           # the gantry-test runner against a scripted peer, no Docker
just demo                   # the Quick Start stack, built from this checkout
```

`GANTRY_TEST_IMAGE` names the server image under test. The recipes default it to `gantry:e2e`, and the Docker tests refuse to start without it. Each fixture under `tests/fixtures` runs as a private Compose project with its own network and a random local port, so the suite leaves `just demo` and port 9090 alone. Every test starts from fresh containers and a fresh Gantry. When a test fails, the Gantry and container logs, `/api/graph` and `/api/status` are saved under `GANTRY_TEST_ARTIFACTS`, or pytest's temporary directory by default; the summary lists the paths.

The TLA+ model checks startup order, fresh readiness evidence and termination for converge and reprobe. `just spec` runs the positive models and `just spec-bugs` the regression examples; the [model notes](spec/README.md) describe their scope.

[AI-assisted development with Gantry](docs/work-project-guide.md) sets up an edit, rebuild, converge and test loop in a monorepo.

## License

MIT. Uses [ELK.js](https://github.com/kieler/elkjs) (EPL-2.0) for graph layout.
