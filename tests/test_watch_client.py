"""Exercise the checked-in test command against a scripted WebSocket peer."""

import base64
from contextlib import contextmanager
import fcntl
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import queue
import runpy
import select
import signal
import socket
import subprocess
import sys
import threading
import time
from urllib.parse import parse_qs, urlsplit

import pytest
import websocket


SCRIPT = Path(__file__).resolve().parents[1] / 'scripts' / 'gantry-test'


@contextmanager
def watch_server(scenario, converge=(), requests=None):
    """Answer one POST per (status, body) in `converge`, then serve one watch unless scenario is None.

    A None body closes the connection unanswered, as Docker's port proxy does before the
    server behind it listens. Each request line is appended to `requests` when given."""
    errors = []
    replies = list(converge)
    requests = [] if requests is None else requests

    class Peer(BaseHTTPRequestHandler):
        def do_POST(self):
            requests.append(f'POST {self.path}')
            status, body = replies.pop(0)
            if body is None:
                self.close_connection = True
                return
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            requests.append(f'GET {urlsplit(self.path).path}')
            try:
                key = self.headers['Sec-WebSocket-Key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
                self.send_response_only(101)
                self.send_header('Upgrade', 'websocket')
                self.send_header('Connection', 'Upgrade')
                digest = hashlib.sha1(key.encode()).digest()
                self.send_header('Sec-WebSocket-Accept', base64.b64encode(digest).decode())
                self.end_headers()
                ws = websocket.WebSocket()
                ws.sock = self.connection
                ws.settimeout(4)

                def send(event, **data):
                    text = json.dumps({'event': event, **data})
                    frame = websocket.ABNF.create_frame(text, websocket.ABNF.OPCODE_TEXT)
                    frame.mask_value = 0  # Server frames are unmasked.
                    self.connection.sendall(frame.format())

                scenario(urlsplit(self.path), send, ws)
            except Exception as error:
                errors.append(error)

    def serve(server):
        for _ in range(len(replies) + (scenario is not None)):
            server.handle_request()

    with HTTPServer(('127.0.0.1', 0), Peer) as server:
        server.timeout = 4
        thread = threading.Thread(target=serve, args=(server,), daemon=True)
        thread.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}'
        finally:
            thread.join(5)
            assert not thread.is_alive()
            if errors:
                raise errors[0]


def start_runner(url, options, command, timeout=4):
    return subprocess.Popen(
        [sys.executable, str(SCRIPT), 'test job', '--url', url, '--timeout', str(timeout), *options, '--', *command],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )


def finish_runner(runner, timeout=4):
    with runner:
        stdout, stderr = runner.communicate(timeout=timeout + 3)
    return subprocess.CompletedProcess(runner.args, runner.returncode, stdout, stderr)


def run_client(url, options, action, *args, timeout=4):
    command = [sys.executable, '-c', action, *map(str, args)]
    return finish_runner(start_runner(url, options, command, timeout), timeout)


def wait_for_file(path):
    end = time.monotonic() + 3
    while not path.exists():
        assert time.monotonic() < end, f'missing {path.name}'
        time.sleep(.01)


@pytest.mark.parametrize('match', ['none', 'before_exit', 'after_exit'])
def test_finishes_after_command_and_requested_match(tmp_path, match):
    started, release, done = [tmp_path / name for name in ('started', 'release', 'done')]
    options = [] if match == 'none' else ['--expect', 'worker.job', '--contains', 'id=a & b']

    def scenario(path, send, ws):
        assert path.path == '/api/watch/target/test%20job'
        params = {'timeout': ['4']}
        if options:
            params.update(expect=['worker.job'], contains=['id=a & b'])
        assert parse_qs(path.query) == params
        assert not started.exists()
        send('armed')
        wait_for_file(started)
        if match == 'before_exit':
            send('matched', probe='worker.job', line='id=a & b')
            assert not select.select([ws.sock], [], [], .12)[0], 'finish before command exit'
        release.touch()
        if match == 'after_exit':
            wait_for_file(done)
            assert not select.select([ws.sock], [], [], .12)[0], 'finish before log match'
            send('matched', probe='worker.job', line='id=a & b')
        assert json.loads(ws.recv()) == {'action': 'finish'}
        assert done.exists()
        send('finished', result='ok')

    action = """
import sys, time
from pathlib import Path
started, release, done = map(Path, sys.argv[1:])
started.touch()
print('test stdout')
print('test stderr', file=sys.stderr)
while not release.exists(): time.sleep(.01)
done.touch()
"""
    with watch_server(scenario) as url:
        result = run_client(url, options, action, started, release, done)
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert json.loads(result.stdout)['result'] == 'ok'
    assert 'test stdout' in result.stderr and 'test stderr' in result.stderr


@pytest.mark.parametrize('reason', ['failed', 'disconnect', 'interrupt'])
def test_watch_failure_stops_the_owned_process_group(tmp_path, reason):
    ready, lock = tmp_path / 'ready', tmp_path / 'lock'
    closed = threading.Event()
    runner = None

    def scenario(_path, send, _ws):
        send('armed')
        wait_for_file(ready)
        send('matched', probe='worker.job', line='finished')
        if reason == 'failed':
            send('finished', result='failed', probe='worker.health', error='worker exited')
        if reason == 'interrupt':
            # Signal the runner this test started. It is still unreaped, so the PID is ours.
            runner.send_signal(signal.SIGTERM)
            closed.wait(4)
        # Returning closes the connection.

    descendant = """
import fcntl, signal, sys, time
from pathlib import Path
signal.signal(signal.SIGTERM, signal.SIG_IGN)
with open(sys.argv[2], 'w') as handle:
    fcntl.flock(handle, fcntl.LOCK_EX)
    Path(sys.argv[1]).touch()
    time.sleep(5)
"""
    action = """
import subprocess, sys, time
subprocess.Popen([sys.executable, '-c', *sys.argv[1:]])
time.sleep(3)
"""
    command = [sys.executable, '-c', action, descendant, str(ready), str(lock)]
    with watch_server(scenario) as url:
        runner = start_runner(url, ['--expect', 'worker.job'], command)
        try:
            result = finish_runner(runner)
        finally:
            closed.set()
    assert result.returncode == (143 if reason == 'interrupt' else 1), result.stdout
    verdict = json.loads(result.stdout)
    assert verdict['result'] == 'failed'
    if reason == 'failed':
        assert verdict['probe'] == 'worker.health' and verdict['error'] == 'worker exited'
    assert_lock_released(lock)


def assert_lock_released(lock):
    """The command's process group held this lock; every member must be gone within a second."""
    with lock.open() as handle:
        end = time.monotonic() + 1
        while True:
            try:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                assert time.monotonic() < end, 'a descendant survived watch cancellation'
                time.sleep(.01)


@pytest.mark.parametrize('status', [23, -signal.SIGTERM])
def test_command_failure_keeps_its_exit_status(status):
    closed = threading.Event()

    def scenario(_path, send, _ws):
        send('armed')
        closed.wait(4)

    action = """
import os, sys
status = int(sys.argv[1])
if status < 0:
    os.kill(os.getpid(), -status)
sys.exit(status)
"""
    with watch_server(scenario) as url:
        try:
            result = run_client(url, [], action, status)
        finally:
            closed.set()
    expected = status if status > 0 else 128 - status
    assert result.returncode == expected
    assert json.loads(result.stdout)['command_exit'] == expected


@pytest.mark.parametrize('queued', [False, True])
def test_failing_command_preserves_a_simultaneous_failed_watch(queued):
    failure = {'event': 'finished', 'result': 'failed', 'probe': 'worker.health',
               'error': 'failure pattern matched', 'line': 'job=42 crashed',
               'timestamp': '2026-12-03T11:13:00.123456789Z'}
    pending = queue.Queue()
    if queued:
        pending.put(failure)
    current = {'event': 'matched', 'probe': 'worker.job'} if queued else failure
    client = runpy.run_path(str(SCRIPT))
    assert client['command_failure'](7, current, pending) == {**failure, 'command_exit': 7}


def test_failed_baseline_does_not_run_command(tmp_path):
    def scenario(_path, send, _ws):
        send('finished', result='failed', error='not running')

    marker = tmp_path / 'unexpected'
    with watch_server(scenario) as url:
        result = run_client(url, [], 'from pathlib import Path; import sys; Path(sys.argv[1]).touch()', marker)
    assert result.returncode == 1
    assert json.loads(result.stdout)['error'] == 'not running'
    assert not marker.exists()


CONVERGED = {'result': 'ok', 'duration_ms': 5, 'actions': {}, 'probes': {}, 'targets': {}}


@pytest.mark.parametrize('named', [[], ['workers']], ids=['watched', 'named'])
def test_converge_waits_for_gantry_then_watches(named):
    """--converge retries a connection dropped unanswered, converges a target, then watches."""
    requests = []

    def scenario(_path, send, ws):
        send('armed')
        assert json.loads(ws.recv()) == {'action': 'finish'}
        send('finished', result='ok')

    with watch_server(scenario, converge=[(200, None), (200, CONVERGED)], requests=requests) as url:
        result = run_client(url, ['--converge', *named], 'pass')
    assert result.returncode == 0, result
    assert json.loads(result.stdout) == {'target': 'test job', 'event': 'finished', 'result': 'ok'}
    converge = f"POST /api/converge/target/{'workers' if named else 'test%20job'}?timeout=4"
    assert requests == [converge, converge, 'GET /api/watch/target/test%20job'], requests


@pytest.mark.parametrize(('reply', 'error'), [
    ((200, {**CONVERGED, 'result': 'failed', 'error': 'probe db.port failed', 'not_green': ['db']}),
     'converge test job failed: probe db.port failed'),
    ((200, {**CONVERGED, 'result': 'failed', 'error': '', 'not_green': ['db', 'app']}),
     'converge test job failed: not green: db, app'),
    ((409, {'error': 'operation in progress'}), 'converge test job refused: operation in progress'),
    ((404, {'error': 'unknown target'}), 'converge test job refused: unknown target'),
], ids=['failed', 'not-green', 'busy', 'unknown'])
def test_a_target_that_does_not_converge_runs_no_command(tmp_path, reply, error):
    marker = tmp_path / 'unexpected'
    with watch_server(None, converge=[reply]) as url:
        result = run_client(url, ['--converge'], 'from pathlib import Path; import sys; Path(sys.argv[1]).touch()',
                            marker)
    assert result.returncode == 1, result
    verdict = json.loads(result.stdout)
    assert verdict['result'] == 'failed' and verdict['error'] == error, verdict
    assert verdict.get('converge') == (reply[1] if reply[0] == 200 else None), verdict
    assert not marker.exists()


def test_converge_gives_up_on_a_gantry_that_never_listens():
    started = time.monotonic()
    result = run_client(UNUSED_URL[1], ['--converge'], 'pass', timeout=1)
    assert result.returncode == 124, result
    verdict = json.loads(result.stdout)
    assert verdict['result'] == 'timeout' and 'did not answer' in verdict['error'], verdict
    assert time.monotonic() - started < 3


def test_an_interrupted_converge_reports_the_signal():
    with socket.socket() as listener:  # Accepts connections but never answers.
        listener.bind(('127.0.0.1', 0))
        listener.listen()
        runner = start_runner(f'http://127.0.0.1:{listener.getsockname()[1]}', ['--converge'], ['true'])
        assert select.select([listener], [], [], 4)[0], 'the runner never connected'
        runner.send_signal(signal.SIGTERM)
        result = finish_runner(runner)
    assert result.returncode == 143, result
    assert json.loads(result.stdout) == {'target': 'test job', 'result': 'failed', 'error': 'SIGTERM'}


def test_command_success_with_no_expected_event_times_out():
    closed = threading.Event()

    def scenario(_path, send, _ws):
        send('armed')
        closed.wait(3)

    with watch_server(scenario) as url:
        try:
            result = run_client(url, ['--expect', 'worker.job'], 'pass', timeout=1)
        finally:
            closed.set()
    assert result.returncode == 124
    verdict = json.loads(result.stdout)
    assert verdict['result'] == 'timeout'
    assert verdict['probe'] == 'worker.job'


def test_command_running_past_the_deadline_times_out_and_is_stopped(tmp_path):
    lock = tmp_path / 'lock'
    closed = threading.Event()

    def scenario(_path, send, _ws):
        send('armed')
        closed.wait(4)

    action = """
import fcntl, sys, time
with open(sys.argv[1], 'w') as handle:
    fcntl.flock(handle, fcntl.LOCK_EX)
    time.sleep(30)
"""
    with watch_server(scenario) as url:
        try:
            result = run_client(url, [], action, lock, timeout=1)
        finally:
            closed.set()
    assert result.returncode == 124, result
    verdict = json.loads(result.stdout)
    assert verdict['result'] == 'timeout' and verdict['error'] == 'test deadline expired', verdict
    assert_lock_released(lock)


@pytest.mark.parametrize(('program', 'status'), [('missing', 127), ('not-executable', 126)])
def test_command_that_cannot_start(tmp_path, program, status):
    closed = threading.Event()

    def scenario(_path, send, _ws):
        send('armed')
        closed.wait(4)

    path = tmp_path / program
    if program == 'not-executable':
        path.write_text('#!/bin/sh\nexit 0\n')
        path.chmod(0o644)
    with watch_server(scenario) as url:
        try:
            result = finish_runner(start_runner(url, [], [str(path)]))
        finally:
            closed.set()
    assert result.returncode == status, result
    verdict = json.loads(result.stdout)
    assert verdict['result'] == 'failed' and str(path) in verdict['error'], verdict



UNUSED_URL = ['--url', 'http://127.0.0.1:9']  # Nothing listens; validation must fail before connecting.


@pytest.mark.parametrize(('arguments', 'message'), [
    ([], 'the following arguments are required: target'),
    (['app', *UNUSED_URL], 'supply the local command after --'),
    (['app', *UNUSED_URL, '--'], 'supply the local command after --'),
    (['app', *UNUSED_URL, '--timeout', '0', '--', 'true'], '--timeout must be between 1 and'),
    (['app', *UNUSED_URL, '--timeout', 'soon', '--', 'true'], "invalid int value: 'soon'"),
    (['app', *UNUSED_URL, '--contains', 'id', '--', 'true'], '--contains requires --expect'),
    (['app', *UNUSED_URL, '--expect', 'worker.job', '--contains', '', '--', 'true'], 'nonempty literal'),
    (['app', '--url', 'ftp://127.0.0.1:9', '--', 'true'], '--url must be a Gantry base URL'),
    (['app', '--url', '127.0.0.1:9', '--', 'true'], '--url must be a Gantry base URL'),
    (['app', '--url', 'http://127.0.0.1:9/?debug=1', '--', 'true'], '--url must be a Gantry base URL'),
], ids=['no-target', 'no-separator', 'no-command', 'zero-timeout', 'text-timeout', 'contains-alone',
        'empty-contains', 'ftp-url', 'bare-host', 'url-query'])
def test_invalid_arguments_exit_2_before_connecting(arguments, message):
    result = subprocess.run([sys.executable, str(SCRIPT), *arguments],
                            capture_output=True, text=True, timeout=10)
    assert result.returncode == 2, result
    assert message in result.stderr, result.stderr
    assert result.stdout == ''
