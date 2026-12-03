"""Readiness, dependency propagation and explicit service controls on real Docker."""

import os
from pathlib import Path
import subprocess
import sys

import pytest

slow = pytest.mark.slow
GROUP_1 = ['postgres', 'redis', 'crash-svc', 'stuck-svc', 'slow-heal', 'fast-heal']


@slow
@pytest.mark.timeout(900)
@pytest.mark.parametrize('script,args', [('ui_test.py', []), ('fuzz_ops.py', ['42', '20'])])
def test_live_graph_scenario(demo, script, args):
    subprocess.run(
        [sys.executable, str(Path(__file__).with_name(script)), *args],
        env={**os.environ, 'GANTRY_URL': demo.base}, check=True, timeout=800,
    )


def test_fresh_converge(demo):
    """All stopped → converge → group 1 green without restarts, log evidence and timings reported."""
    result = demo.converge(timeout=30)
    assert result['result'] == 'ok', result
    assert not result['actions'].get('restarted'), result
    assert sorted(result['actions'].get('started', [])) == sorted(GROUP_1), result
    # About 5.4 s: slow-heal's 5 s initialisation dominates. A lock-order deadlock
    # (a second services write lock inside apply_probe_result) ran into the 30 s
    # deadline; the bound leaves room for Docker on a loaded host.
    assert result['duration_ms'] < 20000, result['duration_ms']
    assert any(p.get('logs') for p in result['probes'].values()), 'no log probe reported its matched lines'
    assert any(p.get('probe_ms') is not None for p in result['probes'].values()), 'no probe reported a timing'

    graph = demo.graph_full()
    for name in GROUP_1:
        assert graph.services[name] == 'green', f'{name}={graph.services[name]}'
    assert graph.targets['infra'] == graph.targets['app'] == 'green', graph.targets
    assert graph.runtimes['flaky-api'] == graph.runtimes['doomed'] == 'stopped', graph.runtimes


@slow
def test_preexisting_crash_starts_once(green):
    green.stop('redis')
    assert green.wait_runtime('crash-svc', 'crashed', timeout=15)
    # Explicit converge can start a container which was already down at entry.
    result = green.converge('crash')
    assert result['result'] == 'ok', result
    assert 'crash-svc' in result['actions'].get('started', []), result
    assert not result['actions'].get('restarted')
    assert green.wait_runtime('crash-svc', 'running')


def test_stuck_service_requires_explicit_restart(green):
    green.stop('postgres')
    assert green.wait_for(lambda: 'dependency check failed' in green.logs('stuck-svc'))

    result = green.converge()
    assert result['result'] == 'failed', result
    assert not result['actions'].get('restarted')
    # The log probe reads the current run's latest match, not the success line from boot.
    assert result['probes']['stuck-svc.dep']['state'] == 'red', result['probes']['stuck-svc.dep']
    broken = green.reprobe_service('stuck-svc')
    assert broken['result'] == 'failed', broken
    dep = broken['probes']['stuck-svc.dep']
    assert dep['state'] == 'red' and any('dependency check failed' in line for line in dep['logs'])
    assert green.graph_full().runtimes['stuck-svc'] == 'running'

    repaired = green.restart('stuck-svc')
    assert repaired['result'] == 'ok' and repaired['actions']['restarted'] == ['stuck-svc'], repaired
    assert green.converge()['result'] == 'ok'


def test_fast_recovery_within_same_request(green):
    green.stop('postgres')
    assert green.wait_for(lambda: 'dependency lost' in green.logs('fast-heal'))
    result = green.converge('fast')
    assert result['result'] == 'ok', result
    assert result['actions'].get('started') == ['postgres']
    assert not result['actions'].get('restarted')
    assert 'stuck-svc.dep' not in result['probes']


def test_reprobe_is_scoped_and_leaves_containers_alone(green):
    checked = green.reprobe_target('fast')
    assert checked['result'] == 'ok', checked
    assert green.graph_full().services['stuck-svc'] == 'green'
    green.stop('redis')
    running = green.reprobe_target('fast')
    assert running['result'] == 'ok', running
    assert 'redis.ready' not in running['probes']
    failed = green.reprobe_target('infra')
    assert failed['result'] == 'failed', failed
    for result in (running, failed):
        assert not result['actions'].get('started')
        assert not result['actions'].get('stopped')
        assert not result['actions'].get('restarted')
    assert green.graph_full().runtimes['redis'] == 'stopped'


@slow
def test_docker_watcher(green):
    green.compose('stop', 'redis')
    assert green.wait_runtime('redis', 'crashed', timeout=10)
    green.compose('start', 'redis')
    assert green.wait_runtime('redis', 'running', timeout=10)


def test_next_operation_is_admitted_after_converge(green):
    assert green.converge(timeout=5)['result'] == 'ok'
    assert green.status()['current_op'] is None
    checked = green.reprobe_all(timeout=5)  # A held lock would answer 409.
    assert checked['result'] == 'ok', checked


@slow
def test_probe_propagation(green):
    """Stop redis → probes that depend on redis go red immediately."""
    green.stop('redis')

    # Dependency chain:
    #   redis.ready → crash-svc.dep → crash-svc.http
    #   redis.ready → slow-heal.dep → slow-heal.http
    # All are red as soon as the stop returns, without waiting for probes to time out.
    probes = green.graph_full().probes
    assert probes['crash-svc.dep'] == 'red'
    assert probes['crash-svc.http'] == 'red'
    assert probes['slow-heal.dep'] == 'red'
    assert probes['slow-heal.http'] == 'red'


@slow
def test_probe_propagation_external_kill(green):
    """Docker kill redis externally → same propagation via watcher."""
    green.compose('kill', 'redis')

    # Watcher detects the kill and propagates within seconds (not probe timeout).
    assert green.wait_probe('crash-svc.dep', 'red', timeout=5), \
        f"crash-svc.dep not red: {green.graph_full().probes}"
    assert green.graph_full().probes['slow-heal.dep'] in ('red', 'stopped')


@slow
def test_converge_reports_start_failure(green):
    """Container removed → converge reports which service failed and why."""
    for svc in ('crash-svc', 'slow-heal', 'redis'):
        assert green.stop(svc)['result'] == 'ok'
    assert green.graph_full().runtimes['redis'] == 'stopped'
    green.compose('rm', '--force', '--stop', 'redis')

    result = green.converge(timeout=30)
    assert result['result'] == 'failed', result
    # Bail out on the start failure instead of burning the 30 s deadline.
    assert result['duration_ms'] < 3000, f"converge took {result['duration_ms']}ms"
    assert 'redis' in result.get('error', ''), result.get('error')
    assert 'redis' in result['actions'].get('start_errors', {}), result['actions']


def test_ws_probe_consistency_after_stop(green):
    """WS snapshot probe states must match API after stop.

    Regression: suppressed probe events on stop caused WS snapshot to show
    stale green probes on stopped services, leading to green edges in UI.
    """
    for key, state in green.graph_full().probes.items():
        if key.split('.')[0] in GROUP_1:
            assert state == 'green', f'pre-stop: {key}={state}'

    green.stop('redis')

    for key, state in green.graph_full().probes.items():
        if key.startswith('redis.'):
            assert state == 'stopped', f'api: {key}={state}'
    ws_redis = green.ws_snapshot()['services']['redis']['probes']
    for name, probe in ws_redis.items():
        assert probe['state'] != 'green', f'ws: redis.{name} is green after stop'

    services = green.graph_full().services
    assert services['crash-svc'] == 'red', services
    assert services['slow-heal'] == 'red', services
