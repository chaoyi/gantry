"""Bounded target watches against isolated Docker containers."""

from contextlib import closing, suppress
import json
import subprocess
import time
from urllib.parse import urlencode

import pytest
import websocket


def watch(client, target='worker', timeout=8, **params):
    query = urlencode({'timeout': timeout, **params})
    return closing(client.connect(f'/api/watch/target/{target}?{query}', timeout=timeout + 5))


def read_event(ws, expected, target='worker'):
    event = json.loads(ws.recv())
    assert event['event'] == expected and event['target'] == target, event
    return event


def finish(ws):
    ws.send(json.dumps({'action': 'finish'}))
    return read_event(ws, 'finished')


def docker_runs(client):
    """A stop, start, restart or recreation changes at least one of these fields."""
    containers = [client.container(s) for s in ('worker', 'gate', 'slow-boot')]
    fields = '{{.Id}} {{.State.Status}} {{.State.StartedAt}} {{.State.FinishedAt}}'
    return subprocess.check_output(['docker', 'inspect', '--format', fields, *containers], text=True)


@pytest.fixture
def ready_worker(timeout_fixture):
    result = timeout_fixture.converge('worker', timeout=12)
    assert result['result'] == 'ok', result
    return timeout_fixture


def test_stopped_baseline_never_starts_worker_or_gate(timeout_fixture):
    client = timeout_fixture
    runtimes = client.graph_full().runtimes
    assert runtimes['worker'] == runtimes['gate'] == 'stopped', runtimes
    before = docker_runs(client)
    with watch(client) as ws:
        result = read_event(ws, 'finished')
        assert result['result'] == 'failed' and result['service'] == 'worker', result
    assert docker_runs(client) == before


def test_watches_share_running_target_with_reprobe(ready_worker):
    client = ready_worker
    assert client.stop('gate')['result'] == 'ok'
    before = docker_runs(client)
    with watch(client) as first, watch(client) as second:
        read_event(first, 'armed')
        read_event(second, 'armed')
        checked = client.reprobe_target('worker', timeout=3)
        assert checked['result'] == 'ok', checked
        assert finish(first)['result'] == 'ok'
        assert finish(second)['result'] == 'ok'
    assert docker_runs(client) == before


def test_whole_service_reprobe_selects_readiness_probes(ready_worker):
    checked = ready_worker.reprobe_service('worker', timeout=3)
    worker_probes = {key for key in checked['probes'] if key.startswith('worker.')}
    assert worker_probes == {'worker.ready', 'worker.upstream'}, checked


def test_restart_of_a_watched_process_fails_the_watch(ready_worker):
    client = ready_worker
    with watch(client) as ws:
        read_event(ws, 'armed')
        client.compose('restart', '--timeout', '1', 'worker')
        result = read_event(ws, 'finished')
        assert result['result'] == 'failed' and result['service'] == 'worker', result
    assert client.wait_runtime('worker', 'running')


def test_failed_readiness_baseline_reports_existing_line(ready_worker):
    client = ready_worker
    offending = 'worker unavailable while opening input for job 31'
    client.write_log('worker', offending)
    try:
        assert client.wait_for(lambda: offending in client.logs('worker'))
        with watch(client) as ws:
            result = read_event(ws, 'finished')
            assert result['result'] == 'failed' and result['probe'] == 'worker.ready', result
            assert result['line'] == offending
    finally:
        client.write_log('worker', 'slow-boot: ready')


@pytest.mark.parametrize('finish_immediately', [False, True], ids=['live', 'finish'])
def test_watch_keeps_first_failure_even_after_immediate_recovery(ready_worker, finish_immediately):
    client = ready_worker
    offending = '  worker unavailable for job 42: "missing input"  '
    recovered = 'slow-boot: ready after job 42'
    with watch(client) as ws:
        read_event(ws, 'armed')
        client.write_log('worker', offending, recovered, fd=2)
        if finish_immediately:
            # The server may already have sent its failure and closed the socket.
            with suppress(BrokenPipeError, ConnectionResetError,
                          websocket.WebSocketConnectionClosedException):
                ws.send(json.dumps({'action': 'finish'}))
        result = read_event(ws, 'finished')
        assert result['result'] == 'failed' and result['probe'] == 'worker.ready', result
        assert result['service'] == 'worker' and result['line'] == offending, result
    check = client.reprobe_target('worker')
    assert check['result'] == 'ok' and check['probes']['worker.ready']['logs'] == [recovered], check


def test_expected_job_event_uses_fresh_lines_and_literal_correlation(ready_worker):
    client = ready_worker
    key = 'job=task.[17]+&batch=2'
    old = f'slow-boot: ready {key} previous completion'
    fresh = f'slow-boot: ready {key} current completion'
    client.write_log('worker', old)
    assert client.wait_for(lambda: old in client.logs('worker'))
    with watch(client, expect='worker.ready', contains=key) as ws:
        read_event(ws, 'armed')
        client.write_log('worker', 'slow-boot: ready job=taskX117&batch=2 unrelated completion', fresh)
        matched = read_event(ws, 'matched')
        assert matched['probe'] == 'worker.ready' and matched['line'] == fresh, matched
        assert matched['timestamp']
        assert finish(ws)['result'] == 'ok'


@pytest.mark.parametrize(('failed_probe', 'offending'), [
    ('worker.ready', 'worker unavailable while flushing the output'),
    ('worker.job', 'job failed job=43 while flushing the output'),
])
def test_failure_after_expected_job_match_still_fails(ready_worker, failed_probe, offending):
    client = ready_worker
    job = 'job=43'
    done = f'job completed {job}'
    with watch(client, 'worker-job', expect='worker.job', contains=job) as ws:
        read_event(ws, 'armed', 'worker-job')
        client.write_log('worker', done)
        matched = read_event(ws, 'matched', 'worker-job')
        assert matched['probe'] == 'worker.job' and matched['line'] == done, matched
        client.write_log('worker', offending, 'slow-boot: ready')
        result = read_event(ws, 'finished', 'worker-job')
        assert result['result'] == 'failed' and result['probe'] == failed_probe, result
        assert result['line'] == offending


def test_explicit_finish_requires_a_fresh_expected_event(ready_worker):
    with watch(ready_worker, expect='worker.ready') as ws:
        read_event(ws, 'armed')
        result = finish(ws)
        assert result['result'] == 'failed' and result['probe'] == 'worker.ready', result


@pytest.mark.parametrize('params', [{}, {'expect': 'worker.ready'}], ids=['healthy', 'missing-event'])
def test_watch_deadline_on_quiet_target(ready_worker, params):
    start = time.monotonic()
    with watch(ready_worker, timeout=2, **params) as ws:
        read_event(ws, 'armed')
        result = read_event(ws, 'finished')
        elapsed = time.monotonic() - start
        assert result['result'] == 'timeout', result
        assert 1.5 <= elapsed < 6, elapsed


@pytest.mark.slow
def test_watch_detects_a_tcp_listener_failing_in_a_running_container(demo):
    converged = demo.converge('unstable', timeout=15)
    assert converged['result'] == 'ok', converged
    with watch(demo, 'unstable', timeout=20) as ws:
        read_event(ws, 'armed', 'unstable')
        result = read_event(ws, 'finished', 'unstable')
        assert result['result'] == 'failed' and result['probe'] == 'doomed.http', result
    assert demo.graph_full().runtimes['doomed'] == 'running'
