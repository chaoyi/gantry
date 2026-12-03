"""Deadlines, cancellation and startup gates on the slow-boot fixture.

The fixture runs three copies of one entrypoint: slow-boot logs "ready" after 10 s,
gate and worker after 2 s; each then listens on TCP 8080. Worker starts after
gate.ready. Every test gets fresh containers and a fresh Gantry with nothing started.
"""

from concurrent.futures import ThreadPoolExecutor

import pytest

slow = pytest.mark.slow
BOOT = 10_000  # slow-boot's BOOT_DELAY in milliseconds
BACKOFF_MAX = 2  # seconds between probe attempts at most (probe_backoff.max in gantry.yaml)


def test_converge_respects_timeout(timeout_fixture):
    """A 2 s deadline on a 10 s boot fails at the deadline with the cause and the probe detail."""
    result = timeout_fixture.converge('all', timeout=2)
    assert result['result'] == 'failed', result
    assert 'timeout' in result['error'].lower(), result['error']
    assert 1900 <= result['duration_ms'] < 3500, result['duration_ms']
    assert 'slow-boot.ready' in result['probes'] and 'all' in result['targets'], result


def test_op_lock_released(timeout_fixture):
    """After a timed-out request the next operation is admitted."""
    client = timeout_fixture
    assert client.converge('all', timeout=2)['result'] == 'failed'
    assert client.status()['current_op'] is None
    assert client.reprobe_all(timeout=5)['result'] in ('ok', 'failed')  # 200, not 409


@slow
def test_no_orphaned_changes(timeout_fixture):
    """Probes cancelled by the deadline do not change state when the container later becomes ready."""
    client = timeout_fixture
    assert client.converge('all', timeout=2)['result'] == 'failed'
    # Docker may finish a start issued before the deadline after the reply; that
    # lifecycle event is observed state, not a probe result. Compare from there.
    assert client.wait_runtime('slow-boot', 'running')
    before = client.graph_full()
    assert before.probes['slow-boot.ready'] != 'green', before
    assert client.wait_for(lambda: 'slow-boot: ready' in client.logs('slow-boot'), timeout=15)
    # A leftover probe would see the ready line within one backoff interval.
    client.wait_for(lambda: client.graph_full() != before, timeout=BACKOFF_MAX + 1)
    after = client.graph_full()
    assert after == before, f'state changed after the request ended: {before} -> {after}'


def test_start_respects_timeout(timeout_fixture):
    """Start reports a timeout at its deadline and leaves the started container running."""
    client = timeout_fixture
    result = client.start('slow-boot', timeout=3)
    assert result['result'] == 'failed', result
    assert 'timeout' in result['error'].lower(), result['error']
    assert 2900 <= result['duration_ms'] < 4500, result['duration_ms']
    assert result['actions']['started'] == ['slow-boot'], result['actions']
    assert client.graph_full().runtimes['slow-boot'] == 'running'


@slow
def test_converge_sufficient_timeout(timeout_fixture):
    """30 s timeout on a 10 s boot succeeds once the ready line appears."""
    result = timeout_fixture.converge('all', timeout=30)
    assert result['result'] == 'ok', result
    assert result['actions']['started'] == ['slow-boot'], result['actions']
    assert BOOT <= result['duration_ms'] <= BOOT + 5000, result['duration_ms']


@slow
def test_restart_stops_promptly_and_waits_for_a_fresh_ready_line(timeout_fixture):
    client = timeout_fixture
    assert client.converge('all', timeout=30)['result'] == 'ok'
    result = client.restart('slow-boot', timeout=30)
    assert result['result'] == 'ok', result
    assert result['actions']['restarted'] == ['slow-boot'], result['actions']
    # The new run needs its own 10 s boot. The entrypoint handles TERM, so the stop
    # does not wait out Docker's 10 s grace period.
    assert BOOT <= result['duration_ms'] < BOOT + 5000, result['duration_ms']


@slow
def test_reprobe_is_a_single_quick_scan(timeout_fixture):
    client = timeout_fixture
    assert client.converge('all', timeout=30)['result'] == 'ok'
    result = client.reprobe_target('all', timeout=10)
    assert result['result'] == 'ok', result
    assert result['duration_ms'] < 2000, result['duration_ms']
    assert not result['actions'].get('started')


def test_one_deadline_spans_several_services(timeout_fixture):
    """The deadline covers the whole request, not each service in turn.

    Alone, gate is ready after about 3.1 s (a 2 s boot, then the TCP probe's next
    backoff attempt) and worker after 2 s, both within 4 s. Worker waits for gate,
    so together they need about 5 s and the request ends at 4 s.
    """
    client = timeout_fixture
    result = client.converge('worker', timeout=4)
    assert result['result'] == 'failed', result
    assert 'timeout' in result['error'].lower(), result['error']
    # Needs container starts well under a second; a saturated Docker daemon misses this.
    assert sorted(result['actions']['started']) == ['gate', 'worker'], \
        f'worker never started, so gate was not ready within 4 s: {result["actions"]}'
    assert 3900 <= result['duration_ms'] < 5000, result['duration_ms']
    assert client.graph_full().targets['worker'] != 'green'


def test_startup_only_gate_and_warm_target(timeout_fixture):
    client = timeout_fixture
    check = client.reprobe_target('worker')
    assert check['result'] == 'failed', check
    assert not check['actions'].get('started')
    assert client.graph_full().runtimes['gate'] == 'stopped'

    # The already-running gate is still warming. An unrelated log probe never passes.
    client.compose('start', 'gate')
    cold = client.converge('worker', timeout=8)
    assert cold['result'] == 'ok', cold
    assert cold['actions']['started'] == ['worker']
    assert 'gate.metrics' not in cold['probes']

    client.stop('worker')
    client.stop('gate')
    cold = client.converge('worker', timeout=8)
    assert cold['result'] == 'ok', cold
    assert set(cold['actions']['started']) == {'worker', 'gate'}
    assert 'gate.metrics' not in cold['probes']
    client.stop('gate')
    warm = client.converge('worker', timeout=3)
    assert warm['result'] == 'ok', warm
    assert not warm['actions'].get('started')
    assert 'gate.ready' not in warm['probes']
    assert client.graph_full().runtimes['gate'] == 'stopped'

    client.write_log('worker', 'worker unavailable')
    failed = client.converge('worker', timeout=3)
    assert failed['result'] == 'failed', failed
    assert 'worker unavailable' in failed['probes']['worker.ready']['logs'][-1]
    client.write_log('worker', 'slow-boot: ready')
    assert client.reprobe_target('worker')['result'] == 'ok'


@slow
def test_old_boot_log_on_attach(timeout_fixture):
    client = timeout_fixture
    initial = client.converge('all', 30)
    assert initial['result'] == 'ok', initial
    client.compose('stop', 'gantry')
    client.compose('restart', 'slow-boot')
    client.start_server()
    check = client.reprobe_target('all')
    assert check['result'] == 'failed', check
    fresh = client.converge('all', 30)
    assert fresh['result'] == 'ok', fresh


def test_consumed_start_gate_may_exit(timeout_fixture):
    client = timeout_fixture
    with ThreadPoolExecutor(max_workers=1) as pool:
        request = pool.submit(client.converge, 'worker', 10)
        assert client.wait_runtime('worker', 'running', timeout=7)
        client.compose('kill', 'gate')
        result = request.result(timeout=5)
    assert result['result'] == 'ok', result
    assert client.wait_runtime('gate', 'crashed')
    assert client.graph_full().targets['worker'] == 'green'


def test_manual_start_only_starts_selected_service(timeout_fixture):
    client = timeout_fixture
    client.compose('start', 'gate')
    result = client.start('worker', timeout=8)
    assert result['result'] == 'failed', result
    assert result['actions'].get('started') == ['worker'], result
    assert 'slow-boot' in result['error']
    runtimes = client.graph_full().runtimes
    assert runtimes['worker'] == 'running' and runtimes['slow-boot'] == 'stopped'


def test_exit_during_request_is_reported(timeout_fixture):
    client = timeout_fixture
    with ThreadPoolExecutor(max_workers=1) as pool:
        request = pool.submit(client.converge, 'all', 30)
        assert client.wait_runtime('slow-boot', 'running')
        client.compose('kill', 'slow-boot')
        result = request.result(timeout=6)
    assert result['result'] == 'failed', result
    assert 'slow-boot' in result['error']
    assert client.wait_runtime('slow-boot', 'crashed')
    assert not result['actions'].get('restarted')
