# Gantry

Gantry starts a Docker Compose test target, checks when its services are ready, and watches them while your test runs. The live graph shows startup dependencies, health checks and the reason a target is blocked. Right-click a service to start, stop, restart or check it.

## Quick Start

```bash
git clone https://github.com/chaoyi/gantry
cd gantry/tests/fixtures/demo
docker compose build
docker compose up --no-start && docker compose start gantry
curl -fsS --retry 5 --retry-connrefused http://localhost:9090/api >/dev/null
curl -fsS -X POST 'http://localhost:9090/api/converge/target/app?timeout=120' \
  | jq -er 'if .result == "ok" then .result else error(tojson) end' &&
  ../../../scripts/gantry-test app -- docker compose exec -T redis redis-cli ping
```

The Redis command prints `PONG` on stderr. The runner writes `{"target":"app","event":"finished","result":"ok"}` to stdout on success. Open http://localhost:9090 for the live dependency graph. On Linux the executable uses `uv`. You can also run `python3 scripts/gantry-test` from the Gantry checkout in a Python 3.9+ environment with `websocket-client` installed.

## How It Works

Add gantry as a service in your `docker-compose.yml`:

```yaml
services:
  gantry:
    image: ghcr.io/chaoyi/gantry:latest
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - ./gantry.yaml:/etc/gantry/config.yaml:ro
    ports:
      - "127.0.0.1:9090:9090"
  # ... your services (no depends_on or healthcheck needed)
```

Gantry reaches Docker through the mounted socket, or through `DOCKER_HOST` when it names a `unix://`, `tcp://` or `http://` endpoint. TLS endpoints are not supported.

Write `gantry.yaml` to describe how your services become ready:

```yaml
services:
  db:
    container: myapp-db-1
    probes:
      port:
        probe: { type: tcp, port: 5432, timeout: 15s }
      ready:
        probe: { type: log, success: "ready to accept connections", timeout: 30s }
        depends_on: [db.port]
  app:
    container: myapp-app-1
    start_after: [db.ready]
    probes:
      http:
        probe: { type: tcp, port: 8080 }
        depends_on: [db.ready]

targets:
  integration:
    probes: [app.ready]
```

### Probes

Health checks that tell gantry when a service is usable:

- **tcp** opens a new connection. Startup retries while the port warms up. Reprobe makes a single attempt.
- **log** looks for a `success` regex and an optional `failure` regex. The latest matching line from the container's current run determines the result. Startup can wait for a new line. A startup milestone can be paired with a TCP probe to check whether the service is still accepting connections.

Probe `timeout` controls how long to wait during start. By default, each probe contributes to the generated `ready` meta-probe, the service badge and whole-service start, restart and reprobe checks. Set `readiness: false` on an event-only probe to omit it from those defaults. A named target can still select the probe explicitly. You can also define `ready` yourself.

### Startup Order and Health Propagation

**`start_after`** controls when a container starts. Once the container starts, a later exit of a startup-only dependency leaves its readiness to its own health checks.

**`depends_on`** controls health propagation — if a dependency goes red, dependents go red too, even if their own check would pass.

Both typically reference the same upstream probes but serve different purposes: `start_after` prevents premature startup, `depends_on` tracks ongoing health.

### Converge and reprobe

Converge checks the probes named by a target and their health dependencies. For each required container that is down when the request begins, it checks its startup gates and starts it once. Independent services can start in parallel. A passing gate releases its dependent as soon as it is ready. Running services are reused and their required health probes are checked afresh.

One deadline covers the whole request (`?timeout=N` seconds, default 60). A failed check, an exit during the request, or an expired deadline returns `result: failed` with the available cause. The containers and their logs are available for debugging. A start that Docker has not confirmed when the request ends is reported in `start_errors`; Docker may still complete it, and the event stream and `/api/status` show the container once it runs. To cycle a running service, choose **Restart** or call the service restart endpoint.

**Reprobe** checks a service or target and its health dependencies without starting containers. **Reprobe All** checks running services and their dependencies. Reading the graph or status shows the most recently observed results. Docker lifecycle events invalidate observations when a container exits or starts a new run.

### Testing a change

In an existing Compose project, rebuild the services affected by the change, recreate those containers and converge the readiness target. This example rebuilds a worker and runs the project's smoke test after `--`.

```bash
set -euo pipefail
docker compose build worker
docker compose up --no-start --no-deps worker
curl -fsS -X POST 'http://localhost:9090/api/converge/target/workers?timeout=60' \
  | jq -er 'if .result == "ok" then .result else error(tojson) end'
scripts/gantry-test workers --timeout 45 -- python3 tests/smoke.py
```

Compose replaces the container only when its image or configuration changed. Converge then starts the new container once and checks its own log lines. Add `--force-recreate` to replace an unchanged container.

`gantry-test` observes an already-running target. It checks the required containers and their readiness probes before launching the command. During the test it follows configured failure patterns in the container logs and checks process identity and TCP connectivity at one-second intervals and at finish. A port outage entirely between TCP samples can go unobserved. A matching failure line fails the watch even if the next line reports recovery. The watch reads the records Docker has received from stdout and stderr through the end of the test.

For an asynchronous job, give its completion message a separate log probe. In this example `worker.ready` checks the listener on port 8080. The `worker-job` target also selects `worker.job`, which matches `job completed [job=ID]` or `job failed [job=ID] ...` in the container log. Use the port your worker listens on and patterns that match its stdout or stderr. A worker that logs JSON or prefixes a timestamp needs patterns matching that format.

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

After converging `workers`, run the submitter under the `worker-job` watch.

```bash
job_id=$(python3 -c 'import uuid; print(uuid.uuid4().hex)')
scripts/gantry-test worker-job --timeout 45 --expect worker.job --contains "[job=$job_id]" \
  -- ./tests/submit-job "$job_id"
```

`--expect` selects a log probe in the target or its health dependencies. The watch skips history for this one probe and accepts matches from the watched container run after arming. `--contains` applies a literal substring to that probe's success and failure lines. A correlated failure or another health failure can still fail the watch after the job marker appears. The runner exits zero once the command, any expected marker and the final health checks all pass. A failure verdict carries the available cause and the matching log line when applicable. An expired deadline yields `"result":"timeout"` and exit status 124.

### State Model

Three levels of abstraction, each showing only what matters:

| Level | States | Purpose |
|-------|--------|---------|
| **Probe** | green, red, probing, pending, stopped | Detailed — individual health checks |
| **Service** | green, red, stopped | Outcome — "is this service ready?" |
| **Target** | green, red, inactive | Goal — "is everything I need ready?" |

**Probe states:** `probing` = actively being checked (pulsing in UI); `pending` = needs check but not running yet; `stopped` = service not running.

**Service states:** `stopped` = not running and not needed by a running service or by a target that has been converged or reprobed. A stopped service that is needed shows `red`.

**Target states:** `inactive` = not yet converged or reprobed.

**Service reasons:** `stopped`, `crashed`, `probe failed`, `waiting for {service}`, `probes pending`.

**Target reasons:** computed by walking the probe dependency chain to find root causes — `service redis stopped`, `probe db.port failed`, `target infra red`.

**Health:** `GET /api/status` reports `healthy: true` while no service and no target is `red`. A `stopped` service and an `inactive` target do not count against it. A running service is `red` until all of its readiness probes have passed, so a target that names only some of them leaves the service `probes pending` and the status unhealthy; reprobe the service, or have the target name the service's generated `ready` probe, which covers all of them. `GET /api/graph` reports `status` as `healthy` or `degraded` by the same rule.

## API

`GET /api` returns the full interface. Gantry accepts one control operation at a time and returns HTTP 409 while busy. An operation runs to completion even if its client disconnects. Read-only watches can overlap each other and control operations. Start, restart, converge, reprobe and watch accept `?timeout=N` in whole seconds (default 60). A timeout of 0 or a value that is not a whole number returns HTTP 400.

```
GET  /api                             This interface, with service and target names
GET  /api/status                      Health summary (states + reasons)
GET  /api/service/:name               Service detail (probes, errors, logs, deps)
GET  /api/target/:name                Target detail (root causes, service states)
GET  /api/graph                       Full topology with probe-level detail

POST /api/converge/target/:name       Bring a target to green
POST /api/start/service/:name         Start and probe a service
POST /api/stop/service/:name          Stop (red cascades to dependents)
POST /api/restart/service/:name       Stop → start → probe
POST /api/reprobe/service/:name       Re-check probes
POST /api/reprobe/target/:name        Re-check target probes
POST /api/reprobe/all                 Check running services and their dependencies
POST /api/message                     Post {"text": ...} (at most 4096 bytes) to the live event stream

WS   /api/ws                          Live events (snapshot with recent history on connect)
WS   /api/watch/target/:name          Observe a named target during a test
```

Every error response has a JSON body with an `error` message. Operation endpoints keep their response shape with `"result": "failed"`. An unknown service or target returns HTTP 404 and an invalid request HTTP 400.

Gantry drives Docker, so it refuses a POST or WebSocket upgrade from another website with HTTP 403: a request carrying an `Origin` header must name the same host and port as its `Host` header. The bundled UI passes, as do clients that send no `Origin`, such as curl, and `gantry-test`, whose `Origin` names the address it connects to. A reverse proxy in front of Gantry must forward the browser's `Host`.

The check does not stop DNS rebinding, where a hostile page's own hostname resolves to Gantry and so names it in both headers. Gantry has no authentication: anyone who can reach its port can start and stop the configured containers. The examples and the compose file that `gantry-cue` generates publish it as `"127.0.0.1:9090:9090"`, which keeps it to the local machine; reach it from elsewhere through an SSH tunnel. `"9090:9090"` would publish it on every interface.

On connect, `/api/ws` sends `{"type":"snapshot", "services", "targets", "current_op", "current_op_since", "events"}`. `current_op` names the control operation running at the end of `events`, whose completion arrives as a later event, or is `null`; `current_op_since` is its start in Unix milliseconds. `events` holds up to the 500 most recent events, oldest first. Each later message is one event, `{category, level, entity, summary, detail?, ts, data}`, continuing exactly where `events` ends. A client that falls behind receives a fresh snapshot, which replaces its state and event history.

For a direct watch client, wait for `armed` before starting the test. With `?expect=service.probe` and optional `&contains=literal`, `matched` reports the fresh line. Send `{"action":"finish"}` after the test succeeds and any expected match arrives. The terminal `finished` message reports `ok`, `failed` or `timeout`. A failed baseline can return `finished` before `armed`.

## CUE Codegen (optional)

For larger setups, `gantry-cue` generates both `docker-compose.yml` and `gantry.yaml` from [CUE](https://cuelang.org/) definitions. See [`samples/`](samples/) for a working example with reusable service templates, shared config, templated filenames, a named volume and a `readiness: false` event probe.

```bash
go install cuelang.org/go/cmd/cue@v0.16.0
cd samples
just generate        # vendor the schema, build gantry-cue, write output/demo
cd output/demo && docker compose build && docker compose up --no-start && docker compose start gantry
```

Setups import the schema as `github.com/chaoyi/gantry`. The samples resolve that import by vendoring: `just vendor` copies [`cue/gantry.cue`](cue/gantry.cue) to `cue.mod/pkg/github.com/chaoyi/gantry/`. Do the same in your own CUE module and run `gantry-cue setups/<name>`, with a binary from `cargo build -p gantry-cue` or the `gantry-cue` asset of the rolling `latest` release.

Build contexts and file sources are relative to the module root: the setup directory or its nearest ancestor that contains `cue.mod`. The output goes to `output/<name>` there and replaces the previous output only when generation succeeds; Ctrl-C or SIGTERM leaves the previous output and removes the partial one. Each build context is copied without `.cue` files, template sources, `.git` or the generator's own `output/`. Symlinks are followed, except a directory link back into a directory being copied. Setup and service names must match `^[a-z0-9][a-z0-9_-]*$`, the service name `gantry` is reserved for the supervisor, and file destinations and Dockerfile paths must stay inside their directory. Before writing, `gantry-cue` checks the generated `gantry.yaml` with gantry's own parser and dependency checks.

`ports` keep their Compose meaning: `"5432"` publishes on an ephemeral host port. gantry itself probes services over the Compose network, so no ports are needed for readiness.

## Formal Spec

The TLA+ model checks startup order, fresh readiness evidence and termination for Converge and Reprobe. Run `just spec` for the positive models and `just spec-bugs` for the regression examples. The [model notes](spec/README.md) describe their scope.

## Running the tests

`just test` runs the Rust unit tests and `just check` the formatting, lints and CUE checks. The Python suite in `tests/` needs Docker, [`uv`](https://docs.astral.sh/uv/) and `just`. Arguments after a recipe go to pytest.

```bash
just e2e                    # build gantry:e2e from this checkout, then run every test
just e2e-run -x -k watch    # rerun against that image without rebuilding it
just test-py-unit           # the gantry-test runner against a scripted peer, no Docker
```

`GANTRY_TEST_IMAGE` names the server image under test. The recipes default it to `gantry:e2e`, and the Docker tests refuse to start without it. Each fixture under `tests/fixtures` runs as a private Compose project with its own network and a random local port, so the suite leaves `just demo` and port 9090 alone. The session builds the fixture images and pulls missing base images. Every test starts from fresh containers and a fresh Gantry. When a test fails, the Gantry and container logs with `/api/graph` and `/api/status` are saved under `GANTRY_TEST_ARTIFACTS`, or pytest's temporary directory by default; the summary lists the paths.

## Guides

[AI-assisted development with Gantry](docs/work-project-guide.md) sets up the edit, rebuild, converge and test loop in a monorepo.

## License

MIT. Uses [ELK.js](https://github.com/kieler/elkjs) (EPL-2.0) for graph layout.
