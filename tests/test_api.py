"""HTTP status codes, the single-operation lock and the event stream."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json

import pytest
import websocket

OPERATIONS = [
    ('post', '/converge/target/worker?timeout=5'),
    ('post', '/start/service/gate?timeout=5'),
    ('post', '/stop/service/gate'),
    ('post', '/restart/service/gate?timeout=5'),
    ('post', '/reprobe/service/gate?timeout=5'),
    ('post', '/reprobe/target/worker?timeout=5'),
    ('post', '/reprobe/all?timeout=5'),
]


def test_busy_server_answers_409_and_still_serves_reads(timeout_fixture):
    client = timeout_fixture
    with ThreadPoolExecutor(max_workers=1) as pool:
        running = pool.submit(client.converge, 'all', 30)
        assert client.wait_for(lambda: client.status()['current_op'], timeout=5), 'converge never started'
        for method, path in OPERATIONS:
            body = client.api(method, path, expect=409)
            assert isinstance(body.get('error'), str) and body['error'], (path, body)
        assert client.graph()['current_op']
        # A watch is read-only, so it may overlap the operation.
        with closing(client.connect('/api/watch/target/worker?timeout=2')) as ws:
            assert json.loads(ws.recv())['event'] in ('armed', 'finished')
        result = running.result(timeout=40)
    assert result['result'] == 'ok', result
    runtimes = client.graph_full().runtimes
    assert runtimes['gate'] == runtimes['worker'] == 'stopped', runtimes  # The rejected requests never ran.


@pytest.mark.parametrize('method, path', [
    ('post', '/converge/target/nope'),
    ('post', '/start/service/nope'),
    ('post', '/stop/service/nope'),
    ('post', '/restart/service/nope'),
    ('post', '/reprobe/service/nope'),
    ('post', '/reprobe/target/nope'),
])
def test_operations_on_unknown_names_answer_404(timeout_stack, method, path):
    body = timeout_stack.api(method, path, expect=404)
    assert 'nope' in body['error'], body


def test_watch_of_an_unknown_target_answers_404(timeout_stack):
    with pytest.raises(websocket.WebSocketBadStatusException) as refused:
        timeout_stack.connect('/api/watch/target/nope?timeout=2')
    assert refused.value.status_code == 404


def test_timeout_beyond_the_clock_answers_400(timeout_stack):
    body = timeout_stack.api('post', f'/reprobe/all?timeout={2**64 - 1}', expect=400)
    assert body['error'], body


def test_message_is_broadcast_on_the_event_stream(timeout_stack):
    client = timeout_stack
    with closing(client.connect()) as ws:
        assert json.loads(ws.recv())['type'] == 'snapshot'
        assert client.message('marker for the timeline') == {'ok': True}
        before = client.events_before_marker(ws)
    messages = [e for e in before if e['category'] == 'message']
    assert [e['data']['text'] for e in messages] == ['marker for the timeline'], before
    assert messages[0]['summary'] == 'marker for the timeline'
