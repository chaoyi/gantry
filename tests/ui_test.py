#!/usr/bin/env python3
"""API-level UI state scenario: the display states the UI renders and the
WebSocket snapshot's agreement with the API.

Drives the demo stack served at GANTRY_URL. Gantry must be freshly started with
nothing converged; test_recovery.py runs this script against a private stack.
"""

import os
import sys

from gantry_client import Gantry, flatten_snapshot, graph_differences, wait_for

client = Gantry(os.environ.get('GANTRY_URL', 'http://localhost:9090'))
PASS = 0
FAIL = 0
GROUP_1 = ['postgres', 'redis', 'crash-svc', 'stuck-svc', 'slow-heal', 'fast-heal']
APP_SERVICES = ['crash-svc', 'stuck-svc', 'slow-heal', 'fast-heal']


def check(name, condition, detail=""):
    global PASS, FAIL
    if condition:
        PASS += 1
        print(f"  PASS  {name}")
    else:
        FAIL += 1
        print(f"  FAIL  {name} — {detail}")


def check_ws_matches_api(label):
    """The WS snapshot must match the API graph for every service, runtime, probe and target."""
    ws = flatten_snapshot(client.ws_snapshot())
    differences = graph_differences(client.graph_full(), ws)
    check(f"ws snapshot matches api ({label})", not differences, '; '.join(differences))


def check_converge(name, result, expected='ok'):
    check(name, result['result'] == expected, f"got {result['result']}: {result.get('error')}")


# ──────────────────────────────────────────────────────────────
print("=== Test 1: Initial state (fresh gantry, nothing converged) ===")
g = client.graph_full()

# Every service is stopped and rendered gray; every target is inactive.
for name in g.services:
    check(f"{name} runtime=stopped", g.runtimes[name] == 'stopped', f"got {g.runtimes[name]}")
    check(f"{name} display=stopped (gray)", g.services[name] == 'stopped', f"got {g.services[name]}")
for name, state in g.targets.items():
    check(f"target {name} inactive", state == 'inactive', f"got {state}")
# No probe shows stale green.
for key, state in g.probes.items():
    check(f"{key} not green", state != 'green', f"got {state}")

# ──────────────────────────────────────────────────────────────
print("\n=== Test 2: Converge infra ===")
check_converge("converge infra ok", client.converge('infra', timeout=60))
g = client.graph_full()
for name in ['postgres', 'redis']:
    check(f"{name} running", g.runtimes[name] == 'running', f"got {g.runtimes[name]}")
    check(f"{name} display=green", g.services[name] == 'green', f"got {g.services[name]}")
check("target infra green", g.targets['infra'] == 'green', f"got {g.targets['infra']}")
check("target app inactive", g.targets['app'] == 'inactive', f"got {g.targets['app']}")
# App services stay stopped and gray: the app target is not active.
for name in APP_SERVICES:
    check(f"{name} stopped", g.runtimes[name] == 'stopped', f"got {g.runtimes[name]}")
    check(f"{name} display=stopped (gray)", g.services[name] == 'stopped', f"got {g.services[name]}")
check_ws_matches_api("after converge infra")

# ──────────────────────────────────────────────────────────────
print("\n=== Test 3: Converge app ===")
check_converge("converge app ok", client.converge('app', timeout=90))
g = client.graph_full()
for name in GROUP_1:
    check(f"{name} running", g.runtimes[name] == 'running', f"got {g.runtimes[name]}")
    check(f"{name} display=green", g.services[name] == 'green', f"got {g.services[name]}")
check("target infra green", g.targets['infra'] == 'green', f"got {g.targets['infra']}")
check("target app green", g.targets['app'] == 'green', f"got {g.targets['app']}")
# Group 2 stays inactive and gray.
for name in ['flaky-api-target', 'unstable']:
    check(f"target {name} inactive", g.targets[name] == 'inactive', f"got {g.targets[name]}")
for name in ['flaky-api', 'doomed']:
    check(f"{name} display=stopped (gray)", g.services[name] == 'stopped', f"got {g.services[name]}")
check_ws_matches_api("after converge app")

# ──────────────────────────────────────────────────────────────
print("\n=== Test 4: Stop postgres → active service shows RED ===")
r = client.stop('postgres')
check("stop postgres ok", r['result'] == 'ok', f"got {r['result']}")
g = client.graph_full()
# Postgres belongs to the active app target, so a stopped postgres is red, not gray.
check("postgres runtime=stopped", g.runtimes['postgres'] == 'stopped', f"got {g.runtimes['postgres']}")
check("postgres display=red (active+stopped)", g.services['postgres'] == 'red', f"got {g.services['postgres']}")
for key, state in g.probes.items():
    if key.startswith('postgres.'):
        check(f"{key} display=stopped", state == 'stopped', f"got {state}")
check("target infra red", g.targets['infra'] == 'red', f"got {g.targets['infra']}")
check("target app red", g.targets['app'] == 'red', f"got {g.targets['app']}")
for key in ['stuck-svc.dep', 'fast-heal.dep']:
    check(f"{key} not green (dep cascade)", g.probes[key] != 'green', f"got {g.probes[key]}")
for name in ['flaky-api', 'doomed']:
    check(f"{name} still gray", g.services[name] == 'stopped', f"got {g.services[name]}")
check_ws_matches_api("after stop postgres")

# ──────────────────────────────────────────────────────────────
print("\n=== Test 5: Explicit service restart and converge ===")
infra = client.converge('infra', timeout=30)
check("infra ready", infra['result'] == 'ok', infra.get('error', ''))
manual = client.restart('stuck-svc', timeout=30)
check("manual restart", manual.get('actions', {}).get('restarted') == ['stuck-svc'], str(manual))
r = client.converge('app', timeout=90)
check("converge never restarts", not r.get('actions', {}).get('restarted'))
check_converge("converge app ok", r)
g = client.graph_full()
check("postgres back green", g.services['postgres'] == 'green', f"got {g.services['postgres']}")
check("target app green", g.targets['app'] == 'green', f"got {g.targets['app']}")

# ──────────────────────────────────────────────────────────────
print("\n=== Test 6: Converge unstable → fails (doomed) ===")
r = client.converge('unstable', timeout=30)
if r['result'] == 'ok':
    # doomed answers for its first ALIVE seconds (10 by default), then stops listening.
    print("  (doomed still alive, waiting for it to break...)")
    broke = wait_for(lambda: client.reprobe_target('unstable', timeout=10)['result'] == 'failed',
                     timeout=30, interval=1)
    check("doomed stops answering", broke, "reprobe of unstable kept passing for 30 s")
    r = client.converge('unstable', timeout=15)
check_converge("converge unstable failed", r, expected='failed')
check("failure has a cause", bool(r.get('error')), f"got {r.get('error')}")
check("failed service named", bool({'doomed', 'flaky-api'}.intersection(r.get('not_green', []))),
      f"got {r.get('not_green')}")
g = client.graph_full()
check("target unstable red", g.targets['unstable'] == 'red', f"got {g.targets['unstable']}")
# flaky-api-target is a dependency of unstable, so the converge activated it.
check("target flaky-api-target activated", g.targets['flaky-api-target'] in ('green', 'red'),
      f"got {g.targets['flaky-api-target']}")

# ──────────────────────────────────────────────────────────────
print("\n=== Test 7: Group isolation ===")
g = client.graph_full()
check("target app still green", g.targets['app'] == 'green', f"got {g.targets['app']}")
for name in ['postgres', 'redis', 'crash-svc', 'stuck-svc']:
    check(f"{name} still green", g.services[name] == 'green', f"got {g.services[name]}")

# ──────────────────────────────────────────────────────────────
print(f"\n{'=' * 60}")
print(f"Results: {PASS} passed, {FAIL} failed")
sys.exit(1 if FAIL else 0)
