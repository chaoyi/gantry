"""API contract of the integrated server.

These tests describe behaviour that lands with the parallel server changes. Run
them against an image built after integration; an older image fails them.
"""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import subprocess
import uuid

import pytest
import websocket

from gantry_client import flatten_graph

FOREIGN_ORIGINS = ['http://evil.example', 'http://127.0.0.1:1']


def assert_json_error(response):
    assert response.headers.get('content-type', '').startswith('application/json'), \
        f'{response.status_code} {response.headers.get("content-type")}: {response.text[:500]}'
    body = response.json()
    assert isinstance(body.get('error'), str) and body['error'], body


def assert_health_matches_states(client):
    """healthy means no service and no target is red; /api/graph status follows the same rule."""
    status, graph = client.status(), client.graph()
    flat = flatten_graph(graph)
    healthy = 'red' not in [*flat.services.values(), *flat.targets.values()]
    assert status['healthy'] is healthy, (status, flat)
    assert graph['status'] == ('healthy' if healthy else 'degraded'), (graph['status'], flat)
    return healthy


def test_health_ignores_stopped_unneeded_services_and_inactive_targets(timeout_fixture):
    client = timeout_fixture
    fresh = client.graph_full()
    assert set(fresh.services.values()) == {'stopped'}, fresh.services
    assert set(fresh.targets.values()) == {'inactive'}, fresh.targets
    assert assert_health_matches_states(client) is True

    # Target all checks only slow-boot.ready. A running service with an unchecked
    # readiness probe is red ("probes pending"), so health is false until the
    # rest of slow-boot is checked.
    assert client.converge('all', timeout=30)['result'] == 'ok'
    assert client.graph_full().services['slow-boot'] == 'red'
    assert assert_health_matches_states(client) is False
    # gate and worker stay stopped and unneeded.
    assert client.reprobe_service('slow-boot', timeout=30)['result'] == 'ok'
    converged = client.graph_full()
    assert converged.services['slow-boot'] == 'green', converged.services
    assert converged.services['gate'] == converged.services['worker'] == 'stopped', converged.services
    assert converged.targets['all'] == 'green', converged.targets
    assert converged.targets['worker'] == converged.targets['worker-job'] == 'inactive', converged.targets
    assert assert_health_matches_states(client) is True

    client.compose('kill', 'slow-boot')
    assert client.wait_for(lambda: client.graph_full().services['slow-boot'] == 'red')
    assert assert_health_matches_states(client) is False


@pytest.mark.parametrize('method, path', [
    ('get', '/service/nope'),
    ('get', '/target/nope'),
    ('post', '/converge/target/nope'),
    ('post', '/start/service/nope'),
    ('post', '/stop/service/nope'),
    ('post', '/restart/service/nope'),
    ('post', '/reprobe/service/nope'),
    ('post', '/reprobe/target/nope'),
    ('get', '/nope'),
])
def test_not_found_answers_carry_a_json_error(timeout_stack, method, path):
    response = timeout_stack.request(method, path)
    assert response.status_code == 404, response.text
    assert_json_error(response)


@pytest.mark.parametrize('method, path, request_options', [
    ('post', '/reprobe/all?timeout=soon', {}),
    ('post', '/message', {'data': 'not json', 'headers': {'Content-Type': 'application/json'}}),
    ('post', '/message', {'data': '{"text": "no content type"}'}),
    ('delete', '/status', {}),
], ids=['bad-timeout', 'bad-json', 'no-content-type', 'wrong-method'])
def test_rejected_requests_carry_a_json_error(timeout_stack, method, path, request_options):
    response = timeout_stack.request(method, path, **request_options)
    assert 400 <= response.status_code < 500, (response.status_code, response.text)
    assert_json_error(response)


def test_zero_timeout_is_rejected_before_anything_runs(timeout_fixture):
    client = timeout_fixture
    statuses = {}
    for path in ['/converge/target/worker', '/start/service/worker', '/restart/service/worker',
                 '/reprobe/service/worker', '/reprobe/target/worker', '/reprobe/all']:
        response = client.request('post', f'{path}?timeout=0')
        statuses[path] = response.status_code
        if response.status_code == 400:
            assert_json_error(response)
    assert set(statuses.values()) == {400}, statuses
    runtimes = client.graph_full().runtimes
    assert set(runtimes.values()) == {'stopped'}, runtimes


@pytest.mark.parametrize('origin', FOREIGN_ORIGINS)
@pytest.mark.parametrize('method, path, body', [
    ('post', '/reprobe/all?timeout=5', None),
    ('post', '/stop/service/gate', None),
    ('post', '/message', {'text': 'cross-origin'}),
])
def test_cross_origin_posts_are_forbidden(timeout_stack, method, path, body, origin):
    response = timeout_stack.request(method, path, json=body, headers={'Origin': origin})
    assert response.status_code == 403, response.text
    assert_json_error(response)


def test_same_origin_and_originless_posts_are_allowed(timeout_stack):
    client = timeout_stack
    same = client.base  # scheme://host:port, matching the Host header requests sends
    assert client.api('post', '/message', json={'text': 'same origin'}, headers={'Origin': same}) == {'ok': True}
    assert client.api('post', '/message', json={'text': 'no origin'}) == {'ok': True}


@pytest.mark.parametrize('origin', FOREIGN_ORIGINS)
@pytest.mark.parametrize('path', ['/api/ws', '/api/watch/target/worker?timeout=2'])
def test_cross_origin_websocket_upgrades_are_forbidden(timeout_stack, path, origin):
    with pytest.raises(websocket.WebSocketBadStatusException) as refused:
        timeout_stack.connect(path, origin=origin).close()
    assert refused.value.status_code == 403


@pytest.mark.parametrize('options', [{'suppress_origin': True}, {'origin': 'same'}], ids=['no-origin', 'same-origin'])
def test_same_origin_and_originless_websockets_are_allowed(timeout_stack, options):
    client = timeout_stack
    if options.get('origin') == 'same':
        options = {'origin': client.base}
    with closing(client.connect('/api/ws', **options)) as ws:
        assert ws.recv()


def op_events(events):
    """(op, completed) for each operation event; a completion carries a result."""
    return [(e['data']['op'], e['data'].get('result') is not None) for e in events if e['category'] == 'op']


def test_restart_emits_one_op_event_pair(timeout_fixture):
    client = timeout_fixture
    # Restart checks every readiness probe of worker, including worker.upstream,
    # which needs slow-boot; target worker checks only worker.ready.
    assert client.converge('all', timeout=30)['result'] == 'ok'
    assert client.converge('worker', timeout=12)['result'] == 'ok'
    with closing(client.connect()) as ws:
        ws.recv()  # snapshot
        assert client.restart('worker', timeout=12)['result'] == 'ok'
        events = client.events_before_marker(ws)
    assert op_events(events) == [('restart', False), ('restart', True)], events


def test_stop_emits_an_op_completion(timeout_fixture):
    client = timeout_fixture
    assert client.converge('worker', timeout=12)['result'] == 'ok'
    with closing(client.connect()) as ws:
        ws.recv()  # snapshot
        assert client.stop('worker')['result'] == 'ok'
        events = client.events_before_marker(ws)
    assert ('stop', True) in op_events(events), events
    completions = [e for e in events if e['category'] == 'op' and e['data'].get('result') is not None]
    assert completions[-1]['data']['result'] == 'ok', completions


def test_unknown_config_key_stops_startup(gantry_image, tmp_path):
    config = tmp_path / 'gantry.yaml'
    config.write_text('services:\n'
                      '  db:\n'
                      '    container: db\n'
                      '    restart_on_fail: true\n'
                      '    probes:\n'
                      '      port:\n'
                      '        probe: { type: tcp, port: 5432 }\n'
                      'targets: {}\n')
    name = f'gantry-config-{uuid.uuid4().hex[:10]}'
    try:
        result = subprocess.run(['docker', 'run', '--name', name, '--network', 'none',
                                 '-v', f'{config}:/etc/gantry/config.yaml:ro', gantry_image],
                                capture_output=True, text=True, timeout=20)
    except subprocess.TimeoutExpired:
        pytest.fail('Gantry kept running with an unknown config key')
    finally:
        subprocess.run(['docker', 'rm', '--force', name], capture_output=True, timeout=30)
    assert result.returncode != 0, result
    assert 'restart_on_fail' in result.stdout + result.stderr, result


def test_ws_snapshot_carries_current_op_and_recent_events(timeout_fixture):
    client = timeout_fixture
    idle = client.ws_snapshot()
    assert 'current_op' in idle and idle['current_op'] is None, idle
    assert isinstance(idle.get('events'), list), idle
    with ThreadPoolExecutor(max_workers=1) as pool:
        running = pool.submit(client.converge, 'worker', 12)
        assert client.wait_for(lambda: client.status()['current_op'], timeout=5), 'converge never started'
        busy = client.ws_snapshot()
        assert busy.get('current_op'), busy
        assert running.result(timeout=30)['result'] == 'ok'
    after = client.ws_snapshot()
    assert after.get('current_op') is None, after
    assert isinstance(after.get('events'), list), after
    assert all(isinstance(e, dict) and 'category' in e for e in after['events']), after['events']
