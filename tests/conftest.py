"""Shared pytest fixtures for the Gantry end-to-end tests.

Each fixture under tests/fixtures runs as a private Compose project with its own
network, container names and host port. GANTRY_TEST_IMAGE names the server image
under test; `just e2e` builds it from this checkout. The session builds the fixture
service images and pulls missing base images itself.
"""

import json
import os
from pathlib import Path
import re
import subprocess
import time
import uuid

import pytest

from gantry_client import Gantry, wait_for

FIXTURES = Path(__file__).parent / 'fixtures'
FAILED = pytest.StashKey[bool]()
EVIDENCE = []


def docker_image(image):
    """Return 'ID created TIME' for a local image, or None when it is absent."""
    try:
        result = subprocess.run(['docker', 'image', 'inspect', '--format', '{{.Id}} created {{.Created}}', image],
                                capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return result.stdout.strip() if result.returncode == 0 else None


def pytest_report_header(config):
    image = os.environ.get('GANTRY_TEST_IMAGE')
    if not image:
        return 'gantry image: GANTRY_TEST_IMAGE is unset (Docker tests will fail)'
    return f'gantry image: {image} {docker_image(image) or "(not found)"}'


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item, call):
    outcome = yield
    if outcome.get_result().failed:
        item.stash[FAILED] = True


def pytest_terminal_summary(terminalreporter):
    if EVIDENCE:
        terminalreporter.section('Gantry evidence from failed tests')
        for path in EVIDENCE:
            terminalreporter.write_line(str(path))


class Stack(Gantry):
    """A fixture's private Compose project and the Gantry server inside it."""

    def __init__(self, name, project, compose_file, services):
        super().__init__()
        self.name = name
        self.project = project
        self.compose_file = compose_file
        self.services = services

    def compose_argv(self, *args):
        return ['docker', 'compose', '-p', self.project, '-f', str(self.compose_file), *args]

    def compose(self, *args, timeout=180):
        command = self.compose_argv(*args)
        result = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
        if result.returncode:
            raise RuntimeError(f'{" ".join(command[5:])} exited {result.returncode}:\n{result.stderr}')
        return result.stdout.strip()

    def container(self, service):
        return f'{self.project}-{service}'

    def logs(self, service):
        return self.compose('logs', '--no-color', '--no-log-prefix', service)

    def write_log(self, service, *lines, fd=1):
        """Append lines to a service's container log through its PID 1 stdout or stderr."""
        self.compose('exec', '-T', service, 'sh', '-c',
                     f'printf "%s\\n" "$@" > /proc/1/fd/{fd}', 'sh', *lines)

    def running(self, service):
        state = subprocess.run(['docker', 'inspect', '--format', '{{.State.Running}}', self.container(service)],
                               capture_output=True, text=True, timeout=30)
        return state.stdout.strip() == 'true'

    def boot(self):
        """Create every container without starting it, then start Gantry alone."""
        self.compose('up', '--no-start', '--pull', 'never', '--no-build')
        self.start_server()

    def start_server(self):
        self.compose('start', 'gantry')
        self.base = 'http://' + self.compose('port', 'gantry', '9090')

        def ready():
            try:
                return self.request('get', '/graph', timeout=2).ok
            except OSError:
                if not self.running('gantry'):
                    raise AssertionError(f'Gantry exited:\n{self.logs("gantry")}') from None
                return False

        assert wait_for(ready, timeout=30), f'Gantry did not answer:\n{self.logs("gantry")}'

    def reset(self):
        """Discard every container, log and observation, then boot again."""
        self.down()
        self.boot()

    def down(self):
        self.compose('down', '--volumes', '--timeout', '0')

    def save_evidence(self, directory):
        directory.mkdir(parents=True, exist_ok=True)
        others = [s for s in self.services if s != 'gantry']
        sources = {
            'ps.txt': lambda: self.compose('ps', '--all'),
            'gantry.log': lambda: self.compose('logs', '--no-color', '--timestamps', 'gantry'),
            'services.log': lambda: self.compose('logs', '--no-color', '--timestamps', *others),
            'graph.json': lambda: json.dumps(self.api('get', '/graph', timeout=5), indent=2),
            'status.json': lambda: json.dumps(self.api('get', '/status', timeout=5), indent=2),
        }
        for name, produce in sources.items():
            try:
                content = produce()
            except Exception as error:  # Evidence is best effort; record why a part is missing.
                content = f'unavailable: {error}'
            (directory / name).write_text(content + '\n')


def stack_config(name, project, image, work):
    """Rewrite a fixture's Compose file and gantry.yaml for a private project."""
    source = FIXTURES / name
    config = json.loads(subprocess.check_output(
        ['docker', 'compose', 'config', '--format', 'json'], cwd=source, text=True, timeout=60,
    ))
    config.pop('name', None)
    config.pop('networks', None)  # Compose assigns the new project's default network.
    services = config['services']
    # Tag fixture builds apart from the images `just demo` and the Quick Start build.
    built = {spec.setdefault('image', f'{name}-{service}')
             for service, spec in services.items() if 'build' in spec and service != 'gantry'}
    for service, spec in services.items():
        spec['container_name'] = f'{project}-{service}'
        if spec.get('image') in built:
            spec['image'] = f'gantry-e2e-{spec["image"]}'
    gantry = services['gantry']
    gantry.pop('build', None)  # The suite tests GANTRY_TEST_IMAGE and never builds the server.
    gantry['image'] = image
    gantry['ports'] = [{'target': 9090, 'host_ip': '127.0.0.1'}]
    config_file = work / 'gantry.yaml'
    contents = (source / 'gantry.yaml').read_text()
    config_file.write_text(contents.replace(f'container: {name}-', f'container: {project}-'))
    for mount in gantry['volumes']:
        if mount['target'] == '/etc/gantry/config.yaml':
            mount['source'] = str(config_file)
    compose_file = work / 'compose.json'
    compose_file.write_text(json.dumps(config, indent=2))
    return compose_file, services


def isolated_stack(name, image, tmp_path_factory):
    work = tmp_path_factory.mktemp(name)
    project = f'gantry-{name}-{uuid.uuid4().hex[:10]}'
    compose_file, services = stack_config(name, project, image, work)
    stack = Stack(name, project, compose_file, list(services))
    builds = [s for s, spec in services.items() if 'build' in spec]
    pulls = [s for s, spec in services.items()
             if s != 'gantry' and 'build' not in spec and not spec['image'].startswith('gantry-e2e-')]
    if builds:
        stack.compose('build', '--quiet', *builds, timeout=900)
    if pulls:
        stack.compose('pull', '--quiet', '--policy', 'missing', *pulls, timeout=900)
    try:
        stack.boot()
        yield stack
    finally:
        stack.down()


@pytest.fixture(scope='session')
def gantry_image():
    image = os.environ.get('GANTRY_TEST_IMAGE')
    if not image:
        pytest.fail('Set GANTRY_TEST_IMAGE to a server image built from this checkout, '
                    'or run `just e2e`, which builds one and runs the suite.', pytrace=False)
    if not docker_image(image):
        pytest.fail(f'Image {image} is not available locally; build it with `just e2e-image`.', pytrace=False)
    return image


@pytest.fixture(scope='session')
def demo_stack(gantry_image, tmp_path_factory):
    yield from isolated_stack('demo', gantry_image, tmp_path_factory)


@pytest.fixture(scope='session')
def timeout_stack(gantry_image, tmp_path_factory):
    yield from isolated_stack('timeout', gantry_image, tmp_path_factory)


@pytest.fixture
def demo(demo_stack):
    """The demo stack with fresh containers and a fresh Gantry; nothing started."""
    demo_stack.reset()
    return demo_stack


@pytest.fixture
def green(demo):
    """The demo stack with the app target converged."""
    result = demo.converge()
    assert result['result'] == 'ok', result
    return demo


@pytest.fixture
def timeout_fixture(timeout_stack):
    """The slow-boot stack with fresh containers and a fresh Gantry; nothing started."""
    timeout_stack.reset()
    return timeout_stack


@pytest.fixture(autouse=True)
def _evidence(request, tmp_path_factory):
    """Keep the logs and state of every stack a failed test used."""
    started = time.time()
    yield
    if not request.node.stash.get(FAILED, False):
        return
    root = Path(os.environ.get('GANTRY_TEST_ARTIFACTS') or tmp_path_factory.getbasetemp() / 'evidence')
    test = re.sub(r'[^A-Za-z0-9_.-]+', '_', request.node.nodeid)[:150]
    for fixture in ('demo_stack', 'timeout_stack'):
        if fixture not in request.fixturenames:
            continue
        try:
            stack = request.getfixturevalue(fixture)
        except (Exception, pytest.fail.Exception):  # It never booted; that failure carries the logs.
            continue
        directory = root / test / stack.name
        stack.save_evidence(directory)
        (directory / 'test.txt').write_text(
            f'{request.node.nodeid}\nstarted {time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(started))}Z\n'
            f'project {stack.project}\nimage {os.environ.get("GANTRY_TEST_IMAGE")}\n')
        EVIDENCE.append(directory)
