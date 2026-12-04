"""The README flows against a real Gantry: converge a target, recreate a changed
service, and run a command under scripts/gantry-test."""

import json
from pathlib import Path
import subprocess
import sys
import uuid

SCRIPT = Path(__file__).resolve().parents[1] / 'scripts' / 'gantry-test'

# Append lines to a container's log through its PID 1 stdout, then wait.
LOG_THEN_WAIT = r'''
import subprocess, sys, time
container, wait, *lines = sys.argv[1:]
for line in lines:
    subprocess.run(['docker', 'exec', container, 'sh', '-c', 'printf "%s\\n" "$1" > /proc/1/fd/1', 'sh', line],
                   check=True)
time.sleep(float(wait))
'''


def gantry_test(stack, target, *options, command, timeout=90):
    return subprocess.run([sys.executable, str(SCRIPT), target, '--url', stack.base, *options, '--', *command],
                          capture_output=True, text=True, timeout=timeout)


def container_id(stack, service):
    return subprocess.check_output(['docker', 'inspect', '--format', '{{.Id}}', stack.container(service)],
                                   text=True, timeout=30).strip()


def test_quick_start(demo):
    """README Quick Start: one call converges app and runs a Redis command under its watch."""
    result = gantry_test(demo, 'app', '--converge', '--timeout', '90', timeout=200,
                         command=demo.compose_argv('exec', '-T', 'redis', 'redis-cli', 'ping'))
    assert result.returncode == 0, result
    assert json.loads(result.stdout) == {'target': 'app', 'event': 'finished', 'result': 'ok'}, result.stdout
    assert 'PONG' in result.stderr, result.stderr


def test_recreated_service_is_started_and_watched(timeout_fixture):
    """README "Testing a change": recreate one service, converge, and test the new run."""
    stack = timeout_fixture
    assert stack.converge('worker', timeout=12)['result'] == 'ok'
    old = container_id(stack, 'worker')
    # A rebuilt image makes `up --no-start --no-deps worker` replace the container.
    stack.compose('up', '--no-start', '--no-deps', '--force-recreate', 'worker')
    new = container_id(stack, 'worker')
    assert new != old and not stack.running('worker')

    result = stack.converge('worker', timeout=12)
    assert result['result'] == 'ok', result
    assert result['actions']['started'] == ['worker'], result['actions']
    assert stack.running('worker') and container_id(stack, 'worker') == new

    watched = gantry_test(stack, 'worker', '--timeout', '20', command=['docker', 'exec', stack.container('worker'), 'true'])
    assert watched.returncode == 0, watched
    assert json.loads(watched.stdout)['result'] == 'ok', watched.stdout


def test_runner_stops_the_command_when_the_watch_fails(timeout_fixture):
    stack = timeout_fixture
    assert stack.converge('worker', timeout=12)['result'] == 'ok'
    line = 'worker unavailable during the test'
    # The command would run for 60 s; the verdict must come from the failure, not the 30 s deadline.
    result = gantry_test(stack, 'worker', '--timeout', '30',
                         command=[sys.executable, '-c', LOG_THEN_WAIT, stack.container('worker'), '60', line])
    assert result.returncode == 1, result
    verdict = json.loads(result.stdout)
    assert verdict['result'] == 'failed', verdict
    assert verdict['probe'] == 'worker.ready' and verdict['line'] == line, verdict
    assert 'command_exit' not in verdict, verdict


def test_runner_waits_for_the_expected_job_event(timeout_fixture):
    """README asynchronous job: only the marker carrying this job's identifier completes the watch."""
    stack = timeout_fixture
    assert stack.converge('worker', timeout=12)['result'] == 'ok'
    job = uuid.uuid4().hex
    lines = [f'job completed [job=other-{job}]', f'job completed [job={job}]']
    result = gantry_test(stack, 'worker-job', '--timeout', '20', '--expect', 'worker.job', '--contains', f'[job={job}]',
                         command=[sys.executable, '-c', LOG_THEN_WAIT, stack.container('worker'), '0', *lines])
    assert result.returncode == 0, result
    verdict = json.loads(result.stdout)
    assert verdict['target'] == 'worker-job' and verdict['result'] == 'ok', verdict
    assert verdict['probe'] == 'worker.job' and verdict['line'] == lines[1], verdict
