# AI-Assisted Development with Gantry

A guide for setting up an AI-driven development loop in a monorepo: from source code to testable services, with observability, persistence, and team collaboration.

## Overview

```
edit → rebuild changed services → converge readiness → run test under watch → inspect result
```

Converge checks whether the target is ready to test. The test command checks application behavior, and Gantry records an observed service failure even if the service recovers before the test ends.

## Workspace Layout

A master repo that references everything. AI works in one directory tree.

```
workspace/
  monorepo/                        # work code (submodule or clone)
    services/
      api/src/
      worker/src/
      libs/shared/
    docker/                        # build overlay (commit on top of existing code)
      manifest.yaml                # service → source → build mapping
      build.sh                     # shared build script
      api/Dockerfile
      worker/Dockerfile
    gantry/                        # test infrastructure
      cue.mod/module.cue
      services/                    # reusable CUE service templates
        api/service.cue
        worker/service.cue
        postgres/service.cue
      setups/                      # environment definitions
        minimal/setup.cue          # simplest (1 service + db)
        integration/setup.cue     # full system
        isolated-api/setup.cue    # single service + deps
      justfile
    tests/                         # test scripts
      smoke.py
      regression.py
    QA.md                          # AI-maintained QA log
  tools/                           # external tool repos (submodules)
    data-loader/                   # each has its own CLAUDE.md
    api-client/
    db-migrator/
  results/                         # test history (separate repo)
  persist.py                       # save test results
  CLAUDE.md                        # AI reads this first
```

## Build System

### manifest.yaml

The single source of truth for what exists and how to build it:

```yaml
services:
  api:
    source: services/api/
    description: "HTTP API server, serves /v1/* endpoints"
  worker:
    source: services/worker/
    description: "Background job processor, consumes from RabbitMQ"
  migrator:
    source: services/migrator/
    description: "Database migration runner, exits after completion"
```

AI reads this to understand: what services exist, where their code lives, what they do.

### build.sh

One script, takes a service name. Enforces commit-before-build so every image is traceable:

```bash
#!/bin/bash
set -euo pipefail
SERVICE=$1

if ! git diff --quiet HEAD; then
    echo "ERROR: uncommitted changes. Commit first."
    exit 1
fi

SHA=$(git rev-parse --short HEAD)
ROOT=$(git rev-parse --show-toplevel)

# Build binary using existing build system
cd "$ROOT" && make build-$SERVICE

# Package into Docker image tagged with commit SHA
cd "$ROOT/docker/$SERVICE"
docker build --build-arg COMMIT_SHA=$SHA -t $SERVICE:$SHA -t $SERVICE:latest .
echo "Built $SERVICE:$SHA"
```

### Per-service Dockerfile

Minimal — just packages a built binary:

```dockerfile
FROM alpine:3.20
ARG COMMIT_SHA=unknown
LABEL org.opencontainers.image.revision=$COMMIT_SHA
COPY bin/api /api
ENTRYPOINT ["/api"]
```

## CUE Service Templates

### Reusable service definitions

Each service gets a CUE template with typed config:

```cue
package api

import "github.com/chaoyi/gantry"

#API: gantry.#Service & {
    config: {
        port:    int | *8080
        db_url:  string
        log_level: string | *"info"
    }
    image: "api:latest"
    env: {
        PORT:      "\(config.port)"
        DB_URL:    config.db_url
        LOG_LEVEL: config.log_level
    }
    volumes: ["./services/api/config.yaml:/app/config.yaml:ro"]
    probes: {
        http: {
            probe: {type: "tcp", port: config.port}
        }
        ready: {
            probe: {type: "log", success: "server started", failure: "fatal error", timeout: "15s"}
            depends_on: ["http"]
        }
    }
}
```

### Setup files

Compose services with shared config, cross-references, and targets:

```cue
package integration

import (
    "github.com/chaoyi/gantry"
    "mycompany/gantry/services/api"
    "mycompany/gantry/services/worker"
    "mycompany/gantry/services/postgres"
)

let _db = postgres.#Postgres & {config: password: "devpass"}
let _dbUrl = "postgres://db:\(_db.config.port)/app"

gantry.#Setup & {
    name: "integration"
    input: {
        db: _db
        api: api.#API & {
            config: db_url: _dbUrl
            start_after: ["db.ready"]
            probes: http: depends_on: ["db.ready"]
        }
        worker: worker.#Worker & {
            config: db_url: _dbUrl
            start_after: ["db.ready", "api.ready"]
            probes: {
                ready: probe: {type: "tcp", port: 8081}
                job: {
                    readiness: false
                    probe: {type: "log", success: "^job completed ", failure: "^job failed "}
                }
            }
        }
    }
    targets: {
        infra: probes: ["db.ready"]
        backend: {
            probes: ["api.ready", "worker.ready"]
            depends_on: ["infra"]
        }
        "worker-job": {
            probes: ["worker.job"]
            depends_on: ["backend"]
        }
    }
    defaults: {
        tcp_probe_timeout: "10s"
        log_probe_timeout: "15s"
    }
}
```

### Multiple setup examples

Provide 2-3 so AI learns the pattern and creates its own:

- **minimal/** — one service + database. Fastest iteration for focused work.
- **integration/** — all services. Full regression test before merge.
- **isolated-api/** — API + its direct deps, nothing else. Debug one service.

AI creates throwaway setups for specific scenarios by copying and adapting.

## AI Workflow

### The core loop

Work from the monorepo root with the integration setup generated and Gantry running. Set `GANTRY_TEST` to `scripts/gantry-test` in the Gantry checkout. For a worker change, rebuild its image with the project build script and recreate only that container. The example build script tags the result as `worker:latest`, which must match the image in the setup.

```bash
set -euo pipefail
export COMPOSE_FILE="$PWD/gantry/output/integration/docker-compose.yml"
export GANTRY_URL=http://localhost:9090
docker/build.sh worker
docker compose up --no-start --no-deps worker
curl -fsS -X POST "$GANTRY_URL/api/converge/target/backend?timeout=60" \
  | jq -er 'if .result == "ok" then .result else error(tojson) end'
"$GANTRY_TEST" backend --timeout 90 -- python3 tests/smoke.py
```

The runner checks the target's required containers and health probes, then starts the command. It follows configured log failures, samples required processes and TCP ports once per second, and checks again at finish. Keep assertions about HTTP responses, database writes or returned values in the test command.

For a job submitted asynchronously, converge `backend` as above and watch `worker-job`. The setup's `worker.ready` checks the listener. Marking `worker.job` with `readiness: false` lets the service report ready before the first job. The `worker-job` target selects the marker explicitly. This example assumes the worker writes `job completed [job=ID]` or `job failed [job=ID] ...` to its container log.

```bash
job_id=$(python3 -c 'import uuid; print(uuid.uuid4().hex)')
"$GANTRY_TEST" worker-job --timeout 90 --expect worker.job --contains "[job=$job_id]" \
  -- ./tests/submit-job "$job_id"
```

The submitter runs after the watch arms. An earlier completion and another job's marker cannot satisfy this request. If the matching event arrives first, observation continues until the test command exits. If the submitter exits first, the runner waits for the event within the same deadline. The runner writes a single JSON verdict to stdout and the command's output to stderr.

### Discovering what to do

AI reads in order:
1. `CLAUDE.md` — top-level instructions, links to everything
2. `docker/manifest.yaml` — what services exist, where code lives
3. `GET http://localhost:9090/api` — full API interface with descriptions
4. `GET http://localhost:9090/api/graph` — current state of all services
5. Tool repos' `CLAUDE.md` — how to use specific tools

### Debugging failures

1. If Converge returns `failed`, inspect its `error`, `actions.start_errors` and per-probe results. Use `GET /api/service/<name>` for current details.
2. For a failed watch, save the runner's JSON verdict alongside the test output. Inspect `service`, `probe`, `error` and `line` when present. The graph shows the most recent global observation, which can differ from the failure that this test captured.
3. For `command failed`, use `command_exit` and the command's stderr. For `timeout`, check whether the command finished and whether the worker emitted the matching marker in time. Compare the exact text from `docker compose logs --no-color --no-log-prefix worker` with the configured regex and the job's literal identifier.
4. Fix the affected service or the failing assertion and repeat the core loop. A fresh run supplies its own evidence.

### Making gantry emit markers

Use `POST /api/message` to annotate the event stream:
```bash
curl -X POST localhost:9090/api/message -H 'Content-Type: application/json' \
  -d '{"text": "Starting API timeout fix"}'
```

Shows in gantry's UI as a MSG event — creates a readable timeline of what AI did and when.

## Observability

### Setup

Add as infrastructure services in CUE, in their own target:

```cue
input: {
    prometheus: #Prometheus & {
        config: scrape_targets: ["api:8080", "worker:8081"]
    }
    grafana: #Grafana & {
        config: prometheus_url: "http://prometheus:9090"
    }
}

targets: {
    backend: probes: ["api.ready", "worker.ready"]
    monitoring: {
        probes: ["prometheus.ready", "grafana.ready"]
        // separate target — tests don't wait for monitoring
    }
}
```

### Endpoints

- **Gantry UI**: http://localhost:9090 — live dependency graph, event stream
- **Grafana**: http://localhost:3000 — dashboards (admin/admin)
- **Prometheus**: http://localhost:9091 — metrics targets. Gantry holds host port 9090, so publish Prometheus's port 9090 on another host port, e.g. `ports: ["9091:9090"]`. Grafana still reaches it as `prometheus:9090` on the Compose network.

### For AI

In CLAUDE.md: "When a service is red but the probe error isn't clear, check Grafana for latency spikes or error rate changes before modifying code."

## External Tools

Tools from other repos run after converge on the compose network. `gantry-cue` writes the integration setup to `gantry/output/integration/`, so Compose names the project `integration` and its network `integration_default`:

```bash
# Sync test data
docker run --rm --network integration_default data-loader sync --tables users,orders

# Run API smoke tests
docker run --rm --network integration_default api-smoketest

# Run database migrations
docker run --rm --network integration_default db-migrator migrate
```

Each tool's repo has its own `CLAUDE.md` with usage instructions. The workspace `CLAUDE.md` lists them with short descriptions.

## Persisting Results

### persist.py

AI calls after each test session:

```python
import json, subprocess, requests, datetime, os

def save_run(notes="", run_dir=None):
    sha = subprocess.check_output(
        ["git", "rev-parse", "--short", "HEAD"]
    ).decode().strip()
    run_id = f"{sha}-{int(datetime.datetime.now().timestamp())}"
    run_dir = run_dir or f"results/{run_id}"
    os.makedirs(run_dir, exist_ok=True)

    # Gantry state
    graph = requests.get("http://localhost:9090/api/graph").json()
    json.dump(graph, open(f"{run_dir}/graph.json", "w"), indent=2)

    # Container logs
    subprocess.run(
        ["docker", "compose", "logs", "--no-color"],
        stdout=open(f"{run_dir}/logs.txt", "w"),
        stderr=subprocess.STDOUT,
    )

    # Setup used
    subprocess.run(["cp", "-r", "gantry/setups/", f"{run_dir}/setups/"])

    # AI notes
    if notes:
        open(f"{run_dir}/notes.md", "w").write(notes)

    # Summary
    status = graph.get("status", "unknown")
    services = {s["name"]: s["state"] for s in graph.get("services", [])}
    summary = {
        "run_id": run_id,
        "commit": sha,
        "timestamp": datetime.datetime.now().isoformat(),
        "status": status,
        "services": services,
        "notes": notes,
    }
    json.dump(summary, open(f"{run_dir}/summary.json", "w"), indent=2)

    print(f"Saved: {run_dir} ({status})")
    return run_dir

if __name__ == "__main__":
    import sys
    save_run(sys.argv[1] if len(sys.argv) > 1 else "")
```

### QA.md

AI appends after each session. Becomes a searchable history:

```markdown
# QA Log

## 2026-03-23 — API timeout fix
- **Commit**: abc123
- **Setup**: integration
- **Changed**: services/api/src/handler.rs — increased timeout from 5s to 30s
- **First attempt**: red — worker.queue failed (stale connection after api restart)
- **Fix**: added reconnect logic in worker/src/queue.rs
- **Final result**: green (all services)
- **Run**: results/abc123-1711151234/

## 2026-03-22 — Worker retry logic
- **Commit**: def456
- **Setup**: isolated-worker
- **Changed**: services/worker/src/retry.rs — exponential backoff
- **Result**: green on first attempt
- **Run**: results/def456-1711064834/
```

AI reads past entries to:
- Avoid repeating known fixes
- Understand which services are flaky
- Know which setups to use for which kind of change

## Team Sharing

### Golden setup

A tagged commit where all tests pass:

```bash
git tag golden-2026-03-23
```

Anyone reproduces:
```bash
git checkout golden-2026-03-23
docker/build.sh all
cd gantry && just up integration   # the setup name is the recipe's argument
# Open http://localhost:9090
```

### Remote demo

For team members without local setup:
1. Run golden setup on a shared VM
2. Expose ports via an SSH tunnel: gantry UI (:9090, published on the VM's loopback only), Grafana (:3000), the services themselves
3. Share the URL — team sees live dependency graph, can run operations

### Code review integration

Before merging a PR, apply the core loop to its changed services and run `"$GANTRY_TEST" backend -- python3 tests/regression.py`. Keep the tested commit, watch verdict and command output with the review results.

## Image → Source Traceability

Every image is labeled with its commit SHA:

```bash
# What commit built this image?
docker inspect api:latest --format '{{index .Config.Labels "org.opencontainers.image.revision"}}'
# → abc123

# What source code?
git show abc123:services/api/src/main.rs

# What was the test result for this build?
ls results/abc123-*/summary.json
```

The chain: image label → commit SHA → source code → test results. All linked, all in git.

## Bug Fix Workflow

When a bug is reported:

1. AI reads bug description
2. AI checks QA.md — has this been seen before?
3. AI creates an isolated setup for the affected service
4. AI reproduces the bug with the readiness check or a watched test that exercises the reported behavior
5. AI fixes the code
6. AI rebuilds the changed services, recreates them, converges readiness and reruns the reproducer under watch
7. AI runs the integration regression command under its target watch
8. AI persists results and updates QA.md
9. AI creates PR with the fix + test results

## Product Development Workflow

When building a new feature:

1. AI reads the feature spec
2. AI creates a new setup with the services involved
3. AI modifies service code
4. AI builds and recreates the changed services and converges the readiness target
5. AI runs a watched test script with assertions about the feature behavior
6. AI runs the integration regression command under watch
7. AI persists results, updates QA.md, creates PR

## Evolving the System

### Adding a new service

1. Add to `docker/manifest.yaml`
2. Create `docker/<service>/Dockerfile`
3. Create `gantry/services/<service>/service.cue`
4. Add to relevant setups
5. AI learns from existing templates — follows the same pattern

### Adding a new tool

1. Clone/submodule into `tools/`
2. Ensure the tool has a `CLAUDE.md`
3. Add reference in workspace `CLAUDE.md`
4. AI reads the tool's docs when it needs it

### Scaling to more environments

```
gantry/setups/
  dev/             # local development (build from source)
  staging/         # staging images (pinned SHAs from CI)
  perf-test/       # reduced services + load generator
  migration/       # old + new service versions side by side
```

Each setup is a CUE file. Cheap to create, easy to share.

### From test loop to CI/CD

CI can use the same setup and runner. This example job changes the API and has the other service images available. Set `GANTRY_TEST` to the checked-out runner in the job environment.

```yaml
# .gitlab-ci.yml
integration-test:
  script:
    - docker/build.sh api
    - (cd gantry && gantry-cue setups/integration)
    - export COMPOSE_FILE="$PWD/gantry/output/integration/docker-compose.yml"
    - docker compose up --no-start && docker compose start gantry
    - curl -fsS --retry 5 --retry-connrefused http://localhost:9090/api >/dev/null
    - curl -fsS -X POST 'http://localhost:9090/api/converge/target/backend?timeout=120' | jq -er 'if .result == "ok" then .result else error(tojson) end'
    - >
      "$GANTRY_TEST" backend --timeout 120 -- python3 tests/regression.py
```

## CLAUDE.md Template

````markdown
# CLAUDE.md

## Project
Monorepo with N services. Uses gantry for service orchestration and testing.

## Structure
- `docker/manifest.yaml` — service list, source paths, descriptions
- `gantry/setups/` — CUE test environments (start with `minimal/` for fast iteration)
- `tools/` — external tools (see each tool's CLAUDE.md)
- `QA.md` — test history and known issues
- `results/` — persisted test runs

## Build
1. Edit source code
2. `git commit -m "description"`
3. `docker/build.sh <service>`
4. Recreate that service with `docker compose up --no-start --no-deps <service>` using the setup's Compose file.

## Test
```bash
curl -fsS -X POST 'http://localhost:9090/api/converge/target/backend?timeout=60' \
  | jq -er 'if .result == "ok" then .result else error(tojson) end' &&
  "$GANTRY_TEST" backend -- python3 tests/smoke.py
```
- API docs: `GET http://localhost:9090/api`
- Live UI: http://localhost:9090

## Debug
- Read the command's stderr and the watch's JSON verdict. Use `GET /api/graph` for current state.
- Container logs: `docker compose logs <service>`
- Grafana: http://localhost:3000
- Check QA.md for known issues before investigating

## After each session
1. Update QA.md with what you changed and why
2. `python3 persist.py "description"`

## Tools
- data-loader: `docker run --rm --network integration_default data-loader sync`
- api-smoketest: `docker run --rm --network integration_default api-smoketest`
See each tool's CLAUDE.md for details.
````
