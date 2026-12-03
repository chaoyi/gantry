# Gantry request model

A cold Converge for the example app starts its database and cache in parallel. It waits for both before starting the app. The database remains a readiness dependency of the app. The cache is only a startup gate, so the app can answer ready after the cache exits. A warm Converge or a check of an already-running app can succeed with the cache down.

[Gantry.tla](Gantry.tla) models one explicit request at a time. Converge can issue one start for each required service observed down at entry. Reprobe takes one sample per required check and can only observe. Both starts and probes have separate dispatch and completion steps, so TLC explores interleavings where independent workers overlap. An observed exit or a different container incarnation in an active branch ends the request with a cause. During Converge a refused connection or a missing log match can retry within the original time budget. A definitive probe failure or expiry of a probe's own time limit ends the request immediately.

A green observation carries the request ID and the boot that supplied the evidence. The model's `green` records represent evidence admissible to the operation. Each new request rechecks its scope while the status view can retain the latest observations. A delayed result from an older request can arrive during the new one. Log samples can contain output from the previous boot, neutral lines, and successive ready and failure matches. The latest relevant match in the current boot decides the sample. A later caller can therefore succeed after a new ready line on the same boot. The first caller keeps its original failure.

## Run the checks

```bash
just spec
just spec-bugs
```

The recipes use Java and `tla2tools.jar`. Set `TLA2TOOLS_JAR` if the jar is outside `~/.cache/tla/tla2tools.jar`. The runner copies the models into a private directory under `/temp` when available and removes its copies, states and traces on exit. Set `TLC_TMPDIR` to choose a different parent. On an unexpected result it prints the full TLC output.

## Checked configurations

[MCGantry.tla](MCGantry.tla) defines both finite instances. TLC 2.19 exhaustively checked the following state spaces with deadlock detection enabled.

| Config | Request and environment bounds | Distinct states | Maximum search depth |
|---|---|---:|---:|
| `Gantry.cfg` | One request, three services, four probes, all eight initial running sets. `app.http` needs `db.ready`, which needs `db.port`. A cold app start also needs `cache.ready`. | 2,841 | 21 |
| `Epochs.cfg` | Two successive calls on one log-probed service. Each call may be a Converge or a check. The environment can report an exit or swap the running incarnation. | 1,776 | 17 |

Both configurations have two abstract clock ticks per request. Only the clock requires weak fairness, meaning a continuously enabled clock eventually advances. Workers may hang indefinitely and probes may miss indefinitely. `RequestTerminates` checks that each pending request reaches ready, diagnosed failure, or its deadline. `DiagnosedFailure` checks the reason and the subject of a failure. `StickyAnswer` checks that later events leave the returned verdict and cause intact until the next explicit call.

The safety checks also cover start authorization, green gates at start, concurrent dispatch, current request and boot evidence, readiness propagation, log ordering, inert stale callbacks, and failure on an observed change of incarnation. Sixteen reachability checks exercise the unmodified model. They require traces for cold and warm success, success after a gate-only service exits, overlapping starts and probes, a successful retry, deadline expiry with a worker outstanding, a successful check, all seven failure causes, and a second request succeeding after a fatal result on the same boot.

## Regression checks

Each config changes one scheduling, evidence, or deadline rule. `just spec-bugs` verifies the exact checked property and TLC exit status. An unexpected pass, a parse error, and an unrelated violation all fail the recipe.

| Config | Deliberate change | Expected violation |
|---|---|---|
| `StartAfterBug.cfg` | Omit a required cold-start gate | `ConditionalStartupScope` |
| `WarmGateBug.cfg` | Include startup-only gates for an already-running consumer or a check | `ConditionalStartupScope` |
| `GateOrderBug.cfg` | Issue a start before its gates are green | `StartRespectsGates` |
| `SerialBug.cfg` | Prevent a ready worker from dispatching while a peer is in flight | `ParallelDispatch` |
| `AutoRestartBug.cfg` | Requeue an observed exit for an unsolicited start | `AuthorizedCommands` |
| `CheckStartsBug.cfg` | Give a check permission to start a missing service | `AuthorizedCommands` |
| `BailBug.cfg` | Report a transient readiness miss as terminal | `DiagnosedFailure` |
| `ReprobeRetryBug.cfg` | Retry a negative single-sample Reprobe | `CheckSamplesOnce` |
| `CachedGreenBug.cfg` | Reuse the previous request's cached green | `NoStaleGreen` |
| `GenGuardBug.cfg` | Apply a queued callback from an earlier request | `NoStaleGreen` |
| `LogWindowBug.cfg` | Accept a previous boot's ready line in a current query | `NoStaleGreen` |
| `LogOrderBug.cfg` | Choose the first matching line in the current boot | `LatestCurrentLogWins` |
| `DeadlineBug.cfg` | Reset the deadline on each transient miss | `RequestTerminates` |

The model treats observations of Docker identity changes as atomic. Docker transport, recognition of timestamp and container boundaries, regex matching, socket protocols, and completion of an already-submitted Docker command after its caller times out are implementation concerns. The finite-state results apply to these two configurations.

TLC covers Converge and Reprobe, and the integration suite checks the bounded WebSocket watch, fresh job matches and live failures against real Docker containers. [Watch integration tests](../tests/test_watch.py)
