#!/usr/bin/env python3
"""Browser smoke check for the embedded Gantry UI.

Loads the UI from a running gantry (default http://localhost:9090) in headless
Chromium and checks, without changing the stack:

- the page loads with no console errors and requests nothing from other hosts;
- every text element renders at 11px or larger;
- target cards list configured probes plus dependency targets only;
- fit-to-view, the zoom buttons and the `f` key change the view;
- selecting a service, a probe and a target fills the inspector from the API,
  and clicking the selected tree row closes it;
- the context menu is made of buttons and closes on Escape;
- with a simulated WS snapshot (event history, a running operation), the event
  list replays the history, the header shows the operation and actions are
  disabled until an `op` completion event arrives, and a refused request
  (HTTP 409) does not mark the server busy.

Usage:
    uv run --with playwright python tests/browser/ui_smoke.py [--url URL] [--chrome PATH] [--local-ui]

--local-ui serves crates/gantry/ui from this checkout instead of the files
embedded in the running binary, so UI edits can be checked without a rebuild.
--chrome selects a browser binary; otherwise Playwright's own Chromium is used
(`playwright install chromium`). Exits non-zero when a check fails.
"""

import argparse
import json
import pathlib
import sys
import urllib.request

from playwright.sync_api import sync_playwright

UI_DIR = pathlib.Path(__file__).resolve().parents[2] / "crates" / "gantry" / "ui"
failures = []


def check(name, ok, detail=""):
    print(f"  {'PASS' if ok else 'FAIL'}  {name}{'' if ok else f' — {detail}'}")
    if not ok:
        failures.append(name)


def open_page(browser, base, local_ui, errors, foreign):
    page = browser.new_page(viewport={"width": 1600, "height": 900})
    page.on("console", lambda m: errors.append(m.text) if m.type == "error" else None)
    page.on("pageerror", lambda e: errors.append(str(e)))
    page.on("request", lambda r: foreign.append(r.url) if not r.url.startswith((base, "data:")) else None)
    if local_ui:
        page.route(f"{base}/", lambda r: r.fulfill(path=str(UI_DIR / "index.html"), content_type="text/html"))
        page.route("**/ui/app.css", lambda r: r.fulfill(path=str(UI_DIR / "app.css"), content_type="text/css"))
        page.route("**/ui/app.js", lambda r: r.fulfill(path=str(UI_DIR / "app.js"), content_type="application/javascript"))
    return page


def load(page, base):
    page.goto(f"{base}/", wait_until="load")
    page.wait_for_selector(".svc-card", timeout=15000)
    page.wait_for_timeout(500)


def inspector_ready(page, kind, title):
    page.wait_for_function(
        """([kind, title]) => {
            const body = document.getElementById('insp-body');
            return !document.getElementById('inspector').hidden
                && document.getElementById('insp-kind').textContent === kind
                && document.getElementById('insp-title').textContent === title
                && !body.textContent.includes('Loading details');
        }""",
        arg=[kind, title], timeout=5000)


SMALL_TEXT = """() => {
    const small = [];
    for (const el of document.querySelectorAll('body *')) {
        if (el.closest('[hidden]') || getComputedStyle(el).display === 'none') continue;
        const hasText = [...el.childNodes].some(n => n.nodeType === 3 && n.textContent.trim());
        if (!hasText) continue;
        const size = parseFloat(getComputedStyle(el).fontSize);
        if (size < 11) small.push(`${el.tagName.toLowerCase()}.${el.getAttribute('class') || ''}: ${size}px`);
    }
    return [...new Set(small)];
}"""


def static_checks(page, base, graph):
    print("Static view")
    small = page.evaluate(SMALL_TEXT)
    check("all text is 11px or larger", not small, ", ".join(small[:5]))

    for tgt in graph["targets"]:
        want = len(tgt.get("direct_probes", [])) + len(tgt.get("depends_on", []))
        got = page.locator(f'.target-card[data-target="{tgt["name"]}"] .probe-hit').count()
        check(f"target {tgt['name']} shows {want} rows", got == want, f"shows {got}")

    marks = page.evaluate("() => [...document.querySelectorAll('#graph-root .mk')].filter(m => !m.dataset.st).length")
    check("every graph mark has a state shape", marks == 0, f"{marks} without state")

    print("Zoom")
    root = lambda: page.get_attribute("#graph-root", "transform")
    page.click("#zoom-in")
    zoomed = root()
    page.keyboard.press("f")
    fitted = root()
    check("zoom in changes the view", zoomed != fitted)
    page.click("#zoom-out")
    check("zoom out changes the view", root() != fitted)
    page.click("#zoom-fit")
    check("fit restores the fitted view", root() == fitted, f"{root()} != {fitted}")
    box = page.evaluate("""() => {
        const r = document.getElementById('graph-root').getBoundingClientRect();
        const c = document.getElementById('center').getBoundingClientRect();
        return r.left >= c.left - 1 && r.right <= c.right + 1 && r.top >= c.top - 1 && r.bottom <= c.bottom + 1;
    }""")
    check("fitted graph lies inside the graph area", box)

    print("Inspector")
    svc = graph["services"][0]
    row = f'.tree-node[data-key="svc:{svc["name"]}"]'
    page.click(row)
    inspector_ready(page, "service", svc["name"])
    check("service inspector shows runtime", "Runtime" in page.inner_text("#insp-body"))
    check("service inspector actions are buttons",
          page.locator("#insp-body .insp-actions button").count() == 4)
    page.click(row)
    check("clicking the selected tree row closes it", page.get_attribute(row, "aria-expanded") == "false")
    probe = next((p for s in graph["services"] for p in s["probes"] if p["name"] != "ready"), None)
    if probe:
        owner = next(s for s in graph["services"] if probe in s["probes"])
        ref = f'{owner["name"]}.{probe["name"]}'
        page.click(f'[data-probe-hit="{ref}"]')
        inspector_ready(page, "probe", ref)
        check("probe inspector shows its type", "Type" in page.inner_text("#insp-body"))
    tgt = graph["targets"][0]
    page.click(f'.tree-node[data-key="tgt:{tgt["name"]}"]')
    inspector_ready(page, "target", tgt["name"])
    check("target inspector lists services", "Services" in page.inner_text("#insp-body"))
    page.keyboard.press("Escape")
    check("Escape clears the selection", page.is_hidden("#inspector"))

    print("Context menu")
    page.click(f'.svc-card[data-svc="{svc["name"]}"] >> nth=0', button="right")
    page.wait_for_selector("#context-menu:not([hidden])")
    tags = page.evaluate("() => [...document.querySelectorAll('#context-menu .menu-item')].map(b => b.tagName)")
    check("menu items are buttons", tags and all(t == "BUTTON" for t in tags), str(tags))
    page.keyboard.press("Escape")
    check("Escape closes the menu", page.is_hidden("#context-menu"))


def simulated_contract(browser, base, local_ui, graph, errors, foreign):
    """Feed the UI a snapshot with history and a running operation."""
    print("Simulated snapshot contract")
    page = open_page(browser, base, local_ui, errors, foreign)
    tgt = graph["targets"][0]["name"]
    svc = graph["services"][0]["name"]
    history = [
        {"category": "op", "level": "info", "entity": tgt, "summary": f"converge [{tgt}]",
         "ts": 1_700_000_000_000, "data": {"op": "converge", "scope": tgt}},
        {"category": "message", "level": "info", "entity": "", "summary": "smoke-history-marker",
         "ts": 1_700_000_000_500, "data": {"text": "smoke-history-marker"}},
    ]
    routes = []

    def handler(ws):
        server = ws.connect_to_server()
        routes.append(ws)

        def relay(message):
            data = json.loads(message)
            if data.get("type") == "snapshot":
                data["events"] = history
                data["current_op"] = f"converge {tgt}"
            ws.send(json.dumps(data))

        server.on_message(relay)
        ws.on_message(lambda m: server.send(m))

    page.route_web_socket("**/api/ws", handler)
    load(page, base)
    rows = page.inner_text("#event-list")
    check("event list replays snapshot history", "smoke-history-marker" in rows)
    op_class = page.get_attribute("#op-status", "class")
    check("header shows the running operation",
          op_class == "running" and f"converge {tgt}" in page.inner_text("#op-status"), op_class)
    page.click(f'.tree-node[data-key="svc:{svc}"]')
    inspector_ready(page, "service", svc)
    disabled = page.evaluate("() => [...document.querySelectorAll('#insp-body [data-action]')].every(b => b.disabled)")
    check("actions are disabled while busy", disabled)

    routes[0].send(json.dumps({"category": "op", "level": "info", "entity": tgt,
                               "summary": f"converge [{tgt}] ok 5ms", "ts": 1_700_000_001_000,
                               "data": {"op": "converge", "scope": tgt, "result": "ok", "duration_ms": 5}}))
    page.wait_for_timeout(300)
    check("op completion clears the busy state", page.get_attribute("#op-status", "class") == "ok")
    enabled = page.evaluate("() => [...document.querySelectorAll('#insp-body [data-action]')].every(b => !b.disabled)")
    check("actions are enabled again", enabled)

    # A refusal can name an operation whose completion has already arrived;
    # the header follows the event stream, not the refusal. The request is
    # answered here and never reaches the server.
    page.route("**/api/reprobe/service/**", lambda route: route.fulfill(
        status=409, content_type="application/json",
        body=json.dumps({"error": f"operation in progress: converge {tgt}"})))
    page.click('#insp-body [data-fk="action:reprobe"]')
    page.wait_for_selector("#toast:not([hidden])")
    check("a refusal says what the server is busy with",
          f"busy with converge {tgt}" in page.inner_text("#toast"), page.inner_text("#toast"))
    header = page.get_attribute("#op-status", "class").split()
    check("a refusal leaves the header idle", "running" not in header, page.inner_text("#op-status"))
    page.close()
    # Chrome logs the arranged refusal as a failed resource.
    errors[:] = [e for e in errors if "status of 409" not in e]


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--url", default="http://localhost:9090")
    ap.add_argument("--chrome", help="browser executable (default: Playwright's Chromium)")
    ap.add_argument("--local-ui", action="store_true", help="serve crates/gantry/ui from this checkout")
    args = ap.parse_args()
    base = args.url.rstrip("/")
    with urllib.request.urlopen(f"{base}/api/graph", timeout=10) as r:
        graph = json.load(r)

    errors, foreign = [], []
    with sync_playwright() as p:
        # A routed document counts as a public address space; let it reach localhost.
        browser = p.chromium.launch(executable_path=args.chrome, headless=True,
                                    args=["--disable-features=LocalNetworkAccessChecks,BlockInsecurePrivateNetworkRequests"])
        page = open_page(browser, base, args.local_ui, errors, foreign)
        load(page, base)
        static_checks(page, base, graph)
        page.close()
        simulated_contract(browser, base, args.local_ui, graph, errors, foreign)
        browser.close()

    print("Page health")
    check("no console errors", not errors, "; ".join(errors[:3]))
    check("no requests to other hosts", not foreign, ", ".join(foreign[:3]))
    print(f"\n{'FAILED: ' + ', '.join(failures) if failures else 'all checks passed'}")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
