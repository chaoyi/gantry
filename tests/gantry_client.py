"""HTTP and WebSocket helpers shared by the pytest suite and the standalone scenarios."""

import json
import time
from typing import NamedTuple
import uuid

import requests
import websocket


class UnexpectedStatus(AssertionError):
    """An API call returned a status other than the one the caller expected."""


class Graph(NamedTuple):
    """Display states keyed by name; probes are keyed by "service.probe"."""

    services: dict
    runtimes: dict
    targets: dict
    probes: dict


def flatten_graph(graph):
    """Flatten a GET /api/graph body."""
    services, runtimes, probes = {}, {}, {}
    for service in graph['services']:
        name = service['name']
        services[name] = service['state']
        runtimes[name] = service['runtime']
        for probe in service['probes']:
            probes[f"{name}.{probe['name']}"] = probe['state']
    targets = {target['name']: target['state'] for target in graph['targets']}
    return Graph(services, runtimes, targets, probes)


def flatten_snapshot(snapshot):
    """Flatten an /api/ws snapshot into the shape flatten_graph returns."""
    services = snapshot.get('services', {})
    return Graph(
        {name: s.get('state') for name, s in services.items()},
        {name: s.get('runtime') for name, s in services.items()},
        {name: t.get('state') for name, t in snapshot.get('targets', {}).items()},
        {f'{name}.{probe}': p.get('state')
         for name, s in services.items() for probe, p in s.get('probes', {}).items()},
    )


def graph_differences(api, ws):
    """List the entries where two flattened graphs disagree."""
    differences = []
    for field in Graph._fields:
        left, right = getattr(api, field), getattr(ws, field)
        for key in sorted(set(left) | set(right)):
            if left.get(key) != right.get(key):
                differences.append(f'{field} {key}: api={left.get(key)} ws={right.get(key)}')
    return differences


def read_until(ws, predicate, timeout=10):
    """Read JSON messages until one satisfies predicate; return (messages before it, the match)."""
    seen = []
    deadline = time.monotonic() + timeout
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f'no matching message within {timeout} s; last messages: {seen[-10:]}')
        ws.settimeout(remaining)
        message = json.loads(ws.recv())
        if predicate(message):
            return seen, message
        seen.append(message)


def wait_for(predicate, timeout=15, interval=0.25):
    """Poll until predicate returns a truthy value or the timeout passes; return the last value."""
    deadline = time.monotonic() + timeout
    while True:
        value = predicate()
        if value or time.monotonic() >= deadline:
            return value
        time.sleep(interval)


class Gantry:
    """Client for one Gantry server. Every API call checks the HTTP status."""

    def __init__(self, base=None):
        self.base = base

    def request(self, method, path, *, timeout=120, **options):
        """Send a request without checking the status; options go to requests."""
        return requests.request(method.upper(), f'{self.base}/api{path}', timeout=timeout, **options)

    def api(self, method, path, *, expect=200, timeout=120, json=None, headers=None):
        """Return the JSON body after checking the status (expect=None skips the check)."""
        response = self.request(method, path, timeout=timeout, json=json, headers=headers)
        if expect is not None and response.status_code != expect:
            raise UnexpectedStatus(f'{method.upper()} /api{path} returned {response.status_code}, '
                                   f'expected {expect}: {response.text[:2000]}')
        return response.json()

    # Operations. The HTTP timeout leaves room for the server-side deadline.
    def converge(self, target='app', timeout=90, **kwargs):
        return self.api('post', f'/converge/target/{target}?timeout={timeout}', timeout=timeout + 10, **kwargs)

    def start(self, service, timeout=30, **kwargs):
        return self.api('post', f'/start/service/{service}?timeout={timeout}', timeout=timeout + 10, **kwargs)

    def stop(self, service, **kwargs):
        return self.api('post', f'/stop/service/{service}', **kwargs)

    def restart(self, service, timeout=60, **kwargs):
        return self.api('post', f'/restart/service/{service}?timeout={timeout}', timeout=timeout + 10, **kwargs)

    def reprobe_service(self, service, timeout=30, **kwargs):
        return self.api('post', f'/reprobe/service/{service}?timeout={timeout}', timeout=timeout + 10, **kwargs)

    def reprobe_target(self, target, timeout=30, **kwargs):
        return self.api('post', f'/reprobe/target/{target}?timeout={timeout}', timeout=timeout + 10, **kwargs)

    def reprobe_all(self, timeout=60, **kwargs):
        return self.api('post', f'/reprobe/all?timeout={timeout}', timeout=timeout + 10, **kwargs)

    def message(self, text):
        return self.api('post', '/message', json={'text': text})

    # Queries
    def graph(self):
        return self.api('get', '/graph')

    def status(self):
        return self.api('get', '/status')

    def graph_full(self):
        return flatten_graph(self.graph())

    def ws_url(self, path):
        assert self.base.startswith(('http://', 'https://')), self.base
        return 'ws' + self.base[len('http'):] + path

    def connect(self, path='/api/ws', timeout=10, **options):
        return websocket.create_connection(self.ws_url(path), timeout=timeout, **options)

    def ws_snapshot(self):
        """Connect to /api/ws, return the snapshot it sends first, and disconnect."""
        ws = self.connect()
        try:
            return json.loads(ws.recv())
        finally:
            ws.close()

    def events_before_marker(self, ws, timeout=10):
        """Post a unique message and return what the event socket delivered before it.

        The event bus keeps order, so this returns every event emitted before the call.
        """
        marker = f'marker {uuid.uuid4().hex}'
        self.message(marker)
        events, _ = read_until(ws, lambda m: m.get('category') == 'message'
                               and m.get('data', {}).get('text') == marker, timeout)
        return events

    wait_for = staticmethod(wait_for)

    def wait_runtime(self, service, runtime, timeout=15):
        return wait_for(lambda: self.graph_full().runtimes.get(service) == runtime, timeout)

    def wait_probe(self, probe, state, timeout=15):
        return wait_for(lambda: self.graph_full().probes.get(probe) == state, timeout)
