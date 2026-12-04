// Gantry UI: plain browser JavaScript served by the gantry binary. No build
// step, no framework, and no requests beyond the gantry server.
'use strict';

// ══════════════════════════════════════════════════════════════════════
// STATE
// ══════════════════════════════════════════════════════════════════════
const S = {
  graph: null,       // from /api/graph (static topology)
  services: {},      // name → { state, runtime, runtime_detail, reason, probes: { name → { state, reason } } }
  targets: {},       // name → { state, reason }
  selection: null,   // item reference: 'svc:x', 'probe:x.y' or 'tgt:x'
  layout: null,      // positions from ELK
  transform: { x: 0, y: 0, scale: 1 },
  userMoved: false,  // the user panned or zoomed since the last fit
};

// ══════════════════════════════════════════════════════════════════════
// CONSTANTS
// ══════════════════════════════════════════════════════════════════════
const CARD_W = 200;
const HEADER_H = 46, PROBE_H = 22, CARD_PAD = 3;
const NAME_Y = 20, STATUS_Y = 37, ANCHOR_Y = 15;   // header baselines and edge anchor
const CHAR_W = 6.8;                                // approx. width of an 11px monospace glyph
const NODE_GAP = 20, MAX_EVENTS = 1000;
const ZOOM_MIN = 0.15, ZOOM_MAX = 3, ZOOM_STEP = 1.2;
const TARGET_PROBE_HINT = 'This probe runs when a target or dependency explicitly requires it.';

const $ = (id) => document.getElementById(id);

// ══════════════════════════════════════════════════════════════════════
// HELPERS
// ══════════════════════════════════════════════════════════════════════
function svgEl(tag, attrs) {
  const el = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [k, v] of Object.entries(attrs || {})) el.setAttribute(k, v);
  return el;
}
function bezier(x1, y1, x2, y2) {
  const dx = Math.abs(x2 - x1) * 0.45;
  return `M${x1},${y1} C${x1 + dx},${y1} ${x2 - dx},${y2} ${x2},${y2}`;
}
// Curve between two points on the same vertical edge, bulging to the left.
function bracket(x, y1, y2) {
  const k = Math.min(70, 12 + Math.abs(y2 - y1) * 0.25);
  return `M${x},${y1} C${x - k},${y1} ${x - k},${y2} ${x},${y2}`;
}
function escHtml(s) {
  return String(s ?? '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}
function fmtMs(ms) {
  if (ms === null || ms === undefined) return '';
  return ms < 1000 ? `${ms}ms` : `${(ms / 1000).toFixed(1)}s`;
}
// Fetch JSON from gantry. Never throws: `error` holds the server's own
// message for a refusal, or says why there is no usable answer.
async function request(url, init) {
  let resp;
  try {
    resp = await fetch(url, init);
  } catch {
    return { status: 0, body: null, error: 'gantry is unreachable' };
  }
  const body = await resp.json().catch(() => null);
  const error = !resp.ok ? body?.error || `HTTP ${resp.status}` : body === null ? 'empty response' : null;
  return { status: resp.status, body, error };
}

// Run the CSS animation that class `cls` gives `el` again from its start.
function replayAnimation(el, cls) {
  el.classList.remove(cls);
  el.getBoundingClientRect();
  el.classList.add(cls);
}

// Shorten an SVG text to maxW pixels, ending with an ellipsis.
function fitText(el, text, maxW) {
  text = text || '';
  if (el.dataset.full === text) return;
  el.dataset.full = text;
  el.textContent = text;
  if (!text || el.getComputedTextLength() <= maxW) return;
  let lo = 0, hi = text.length;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    el.textContent = text.slice(0, mid) + '…';
    if (el.getComputedTextLength() <= maxW) lo = mid; else hi = mid - 1;
  }
  el.textContent = text.slice(0, lo) + '…';
}

// ══════════════════════════════════════════════════════════════════════
// ITEM REFERENCES AND TOPOLOGY LOOKUPS
// ══════════════════════════════════════════════════════════════════════
// A probe reference as configured: 'service.probe'.
function splitRef(ref) {
  const i = ref.indexOf('.');
  return i < 0 ? [ref, ''] : [ref.slice(0, i), ref.slice(i + 1)];
}
function refLabel(ref) { const [s, p] = splitRef(ref); return p === 'ready' ? s : ref; }
// An item reference names what the UI selects, inspects and marks:
// 'svc:NAME', 'probe:SERVICE.PROBE' or 'tgt:NAME'.
function parseRef(ref) {
  const i = ref.indexOf(':');
  return [ref.slice(0, i), ref.slice(i + 1)];
}
const KIND_WORD = { svc: 'service', probe: 'probe', tgt: 'target' };
// The item a configured probe reference stands for; `ready` stands for its service.
function probeItem(ref) { const [s, p] = splitRef(ref); return p === 'ready' ? `svc:${s}` : `probe:${ref}`; }
// The item an event is about. An operation or a message names a target or a service.
function eventItem(category, e) {
  if (category === 'service') return `svc:${e}`;
  if (category === 'target') return `tgt:${e}`;
  if (e.includes('.')) return `probe:${e}`;
  return tgtByName(e) ? `tgt:${e}` : svcByName(e) ? `svc:${e}` : null;
}
// The graph card that shows an item.
function cardOf(ref) { const [kind, id] = parseRef(ref); return kind === 'tgt' ? ref : `svc:${splitRef(id)[0]}`; }
function svcByName(name) { return S.graph?.services.find(s => s.name === name); }
function tgtByName(name) { return S.graph?.targets.find(t => t.name === name); }
// A service's probes as its card and tree list them: all but the generated `ready`.
function visibleProbes(svc) { return svc.probes.filter(c => c.name !== 'ready'); }

// ══════════════════════════════════════════════════════════════════════
// STATE VOCABULARY — marks and words (colours are in app.css)
// ══════════════════════════════════════════════════════════════════════
const STATE_WORD = { green: 'green', red: 'red', probing: 'checking', pending: 'pending', stopped: 'stopped', inactive: 'inactive' };

function markKind(st) {
  return (st === 'green' || st === 'red' || st === 'probing' || st === 'pending') ? st : 'stopped';
}
// A dependency that is not green, checking or pending blocks its dependent.
function depState(st) { return (st === 'green' || st === 'probing' || st === 'pending') ? st : 'red'; }

// SVG mark: filled circle = green, cross = red, spinning arc = checking,
// ring = pending, dash = stopped/inactive.
function newSvgMark(x, y, r) {
  return svgEl('g', { class: 'mk', transform: `translate(${x},${y})`, 'data-r': r });
}
function setSvgMark(g, st) {
  const kind = markKind(st);
  if (g.dataset.st === kind) return;
  g.dataset.st = kind;
  const r = Number(g.dataset.r);
  let shape;
  if (kind === 'green') shape = svgEl('circle', { r, class: 'mk-fill' });
  else if (kind === 'red') {
    const a = (r * 0.8).toFixed(2);
    shape = svgEl('path', { d: `M-${a},-${a}L${a},${a}M${a},-${a}L-${a},${a}`, class: 'mk-cross' });
  } else if (kind === 'probing') shape = svgEl('circle', { r, class: 'mk-spin', pathLength: 4 });
  else if (kind === 'pending') shape = svgEl('circle', { r: r - 0.5, class: 'mk-ring' });
  else shape = svgEl('line', { x1: -r, x2: r, y1: 0, y2: 0, class: 'mk-dash' });
  g.replaceChildren(shape);
}
// HTML mark; with a ref ('svc:x', 'probe:x.y', 'tgt:x') it follows live state.
function markHtml(st, ref) {
  return `<span class="mark" data-st="${markKind(st)}"${ref ? ` data-ref="${escHtml(ref)}"` : ''} aria-hidden="true"></span>`;
}

// ══════════════════════════════════════════════════════════════════════
// STATE ACCESSORS
// ══════════════════════════════════════════════════════════════════════
function probeState(svc, probe) { return S.services[svc]?.probes?.[probe]?.state || 'stopped'; }
function svcState(name) { return S.services[name]?.state || 'stopped'; }
function targetState(name) { return S.targets[name]?.state || 'inactive'; }
// A probe of a service that is not needed and not running shows as stopped.
function effProbeState(svc, probe) { return svcState(svc) === 'stopped' ? 'stopped' : probeState(svc, probe); }
// Header mark of a service: its outcome, or checking/pending while readiness is in flight.
function svcMarkState(name) {
  const st = svcState(name);
  if (st === 'red') {
    const ready = probeState(name, 'ready');
    if (ready === 'probing' || ready === 'pending') return ready;
  }
  return st;
}
function svcReason(name) { return svcState(name) === 'red' ? S.services[name].reason : null; }
function svcStatusText(name) {
  const st = svcState(name);
  if (st === 'green') return 'ready';
  if (st === 'red') return svcReason(name) || 'not ready';
  return 'stopped';
}
function targetStatusText(name) {
  const st = targetState(name);
  if (st === 'green') return 'ready';
  if (st === 'red') return S.targets[name]?.reason || 'not ready';
  return 'inactive';
}
function probeReason(svc, probe) {
  const st = effProbeState(svc, probe);
  if (st === 'green' || st === 'stopped') return null;
  return S.services[svc]?.probes?.[probe]?.reason || null;
}
function refState(ref) {
  const [kind, id] = parseRef(ref);
  if (kind === 'svc') return svcMarkState(id);
  if (kind === 'tgt') return targetState(id);
  const [s, p] = splitRef(id);
  return effProbeState(s, p);
}
// Short text shown beside a tree row; empty when the row is healthy.
function refNote(ref) {
  const [kind, id] = parseRef(ref);
  if (kind === 'svc') {
    const st = svcState(id);
    return st === 'green' ? '' : svcStatusText(id);
  }
  if (kind === 'tgt') return targetState(id) === 'red' ? targetStatusText(id) : '';
  const [s, p] = splitRef(id);
  return effProbeState(s, p) === 'red' ? (probeReason(s, p) || 'red') : '';
}

// ══════════════════════════════════════════════════════════════════════
// STATE MUTATIONS — all state changes go through these three functions
// ══════════════════════════════════════════════════════════════════════

// A service's entry in S.services, from /api/graph or the WS snapshot;
// `probes` lists [name, { state, reason }] pairs.
function serviceRecord(d, probes) {
  const rec = { state: d.state, runtime: d.runtime, runtime_detail: d.runtime_detail ?? null, reason: d.reason ?? null, probes: {} };
  for (const [name, p] of probes) rec.probes[name] = { state: p.state, reason: p.reason ?? null };
  return rec;
}

// State from /api/graph, for whatever the WS snapshot has not set yet.
function initState(graph) {
  for (const svc of graph.services) S.services[svc.name] ??= serviceRecord(svc, svc.probes.map(p => [p.name, p]));
  for (const tgt of graph.targets) S.targets[tgt.name] ??= { state: tgt.state, reason: tgt.reason ?? null };
}

// Bulk state from the WS snapshot.
function applySnapshot(msg) {
  for (const [name, d] of Object.entries(msg.services || {})) S.services[name] = serviceRecord(d, Object.entries(d.probes || {}));
  for (const [name, d] of Object.entries(msg.targets || {})) S.targets[name] = { state: d.state, reason: d.reason ?? null };
}

// Incremental state from a single WS event.
function applyEvent(ev) {
  const d = ev.data;
  if (!d) return;
  if (ev.category === 'service') {
    const s = S.services[d.service];
    if (!s) return;
    s.state = d.display_state || d.state;
    if (d.state) s.runtime = d.state;
    s.reason = d.reason ?? null;
    if (d.state === 'running') s.runtime_detail = null;
    else if (ev.detail?.length) s.runtime_detail = ev.detail[0];
    // Probe display follows the container: a stopped container's probes are
    // stopped and a crashed one's are red, whether or not the server sends them.
    if (d.state === 'stopped' || d.state === 'crashed') {
      const st = d.state === 'stopped' ? 'stopped' : 'red';
      for (const p of Object.values(s.probes)) p.state = st;
    }
  } else if (ev.category === 'probe_state') {
    const [svc, probe] = splitRef(d.probe || '');
    const s = S.services[svc];
    if (!s || !probe) return;
    s.probes[probe] = { state: d.display_state || d.state, reason: d.reason ?? null };
  } else if (ev.category === 'target') {
    if (d.target) S.targets[d.target] = { state: d.state, reason: d.state === 'red' ? (d.reason ?? null) : null };
  }
}

// ══════════════════════════════════════════════════════════════════════
// VIEW UPDATE — syncs the graph, tree and inspector to state
// ══════════════════════════════════════════════════════════════════════
function updateView() {
  if (!S.graph) return;
  Graph.update();
  syncDomMarks($('left-panel'));
  syncDomMarks($('inspector'));
}

// HTML marks and notes name their item in data-ref and data-note-ref.
function syncDomMarks(root) {
  root.querySelectorAll('.mark[data-ref]').forEach(el => {
    const k = markKind(refState(el.dataset.ref));
    if (el.dataset.st !== k) el.dataset.st = k;
  });
  root.querySelectorAll('[data-note-ref]').forEach(el => {
    const ref = el.dataset.noteRef;
    const note = refNote(ref);
    const st = refState(ref) === 'red' ? 'red' : '';
    if (el.textContent !== note || el.dataset.st !== st) {
      el.textContent = note;
      el.title = note;
      el.dataset.st = st;
    }
  });
}

// ══════════════════════════════════════════════════════════════════════
// LAYOUT (ELK.js powered)
// ══════════════════════════════════════════════════════════════════════
// Card geometry: a header, then one row per probe, dependency or target.
function rowY(i) { return HEADER_H + CARD_PAD + i * PROBE_H; }
function svcCardH(svc) { return HEADER_H + visibleProbes(svc).length * PROBE_H + CARD_PAD * 2; }
// Row of a probe on its service card; -1 for `ready` and unknown probes,
// whose edges attach to the card header.
function probeRow(svc, probeName) { return svc ? visibleProbes(svc).findIndex(c => c.name === probeName) : -1; }

const Layout = {
  async compute(graph) {
    const svcs = graph.services;
    const tgts = graph.targets;
    const svcMap = {};
    for (const s of svcs) svcMap[s.name] = s;
    const tgtMap = {};
    for (const t of tgts) tgtMap[t.name] = t;

    const portOf = (ref, side) => {
      const [s, p] = splitRef(ref);
      if (!svcMap[s]) return null;
      return probeRow(svcMap[s], p) >= 0 ? `${ref}.${side}` : `${s}.header.${side}`;
    };

    // Services go through ELK; targets are positioned manually in a column.
    const elkNodes = [];
    const elkEdges = [];
    let edgeId = 0;
    for (const svc of svcs) {
      const ports = [
        { id: `${svc.name}.header.in`, width: 1, height: 1, x: 0, y: ANCHOR_Y, layoutOptions: { 'port.side': 'WEST' } },
        { id: `${svc.name}.header.out`, width: 1, height: 1, x: CARD_W, y: ANCHOR_Y, layoutOptions: { 'port.side': 'EAST' } },
      ];
      visibleProbes(svc).forEach((probe, i) => {
        const y = rowY(i) + PROBE_H / 2;
        ports.push({ id: `${svc.name}.${probe.name}.out`, width: 1, height: 1, x: CARD_W, y, layoutOptions: { 'port.side': 'EAST' } });
        ports.push({ id: `${svc.name}.${probe.name}.in`, width: 1, height: 1, x: 0, y, layoutOptions: { 'port.side': 'WEST' } });
      });
      elkNodes.push({ id: svc.name, width: CARD_W, height: svcCardH(svc), ports,
        layoutOptions: { 'portConstraints': 'FIXED_POS' } });
    }
    for (const svc of svcs) {
      for (const ref of svc.start_after) {
        const src = portOf(ref, 'out');
        if (src) elkEdges.push({ id: `e${edgeId++}`, sources: [src], targets: [`${svc.name}.header.in`] });
      }
      for (const probe of visibleProbes(svc)) {
        for (const ref of (probe.depends_on || [])) {
          if (splitRef(ref)[0] === svc.name) continue;
          const src = portOf(ref, 'out');
          if (src) elkEdges.push({ id: `e${edgeId++}`, sources: [src], targets: [`${svc.name}.${probe.name}.in`] });
        }
      }
    }

    const elk = new ELK();
    const result = await elk.layout({
      id: 'root',
      layoutOptions: {
        'algorithm': 'layered',
        'direction': 'RIGHT',
        'spacing.nodeNode': '24',
        'spacing.nodeNodeBetweenLayers': '80',
        'spacing.edgeNode': '20',
        'spacing.edgeEdge': '12',
        'spacing.componentComponent': '40',
        'nodePlacement.strategy': 'NETWORK_SIMPLEX',
        'nodePlacement.favorStraightEdges': 'true',
        'layering.strategy': 'NETWORK_SIMPLEX',
        'crossingMinimization.strategy': 'LAYER_SWEEP',
      },
      children: elkNodes,
      edges: elkEdges,
    });

    const positions = {};
    let maxX = 0, svcMinY = Infinity, svcMaxY = -Infinity;
    for (const node of result.children) {
      positions[node.id] = { x: node.x, y: node.y, w: node.width, h: node.height };
      maxX = Math.max(maxX, node.x + node.width);
      svcMinY = Math.min(svcMinY, node.y);
      svcMaxY = Math.max(svcMaxY, node.y + node.height);
    }

    // Targets: one column to the right, grouped by the services they need,
    // ordered by depth within a group.
    const tgtDepth = {};
    function calcDepth(name) {
      if (tgtDepth[name] !== undefined) return tgtDepth[name];
      const t = tgtMap[name];
      tgtDepth[name] = 0;
      if (t?.depends_on?.length) tgtDepth[name] = Math.max(...t.depends_on.map(d => calcDepth(d) + 1));
      return tgtDepth[name];
    }
    for (const t of tgts) calcDepth(t.name);

    const tgtH = (t) => HEADER_H + ((t.depends_on || []).length + t.direct_probes.length) * PROBE_H + CARD_PAD * 2;
    const tgtCentroid = (t) => {
      const ys = (t.probes || []).map(p => positions[splitRef(p)[0]]).filter(Boolean).map(p => p.y + p.h / 2);
      return ys.length ? ys.reduce((a, b) => a + b, 0) / ys.length : 0;
    };
    const sorted = [...tgts].sort((a, b) => {
      const ca = tgtCentroid(a), cb = tgtCentroid(b);
      if (Math.abs(ca - cb) > 50) return ca - cb;
      return (tgtDepth[a.name] || 0) - (tgtDepth[b.name] || 0);
    });
    const total = sorted.reduce((s, t) => s + tgtH(t) + NODE_GAP, -NODE_GAP);
    let y = (svcMinY + svcMaxY) / 2 - total / 2;
    for (const t of sorted) {
      const h = tgtH(t);
      positions[`target:${t.name}`] = { x: maxX + 100, y, w: CARD_W, h };
      y += h + NODE_GAP;
    }
    return positions;
  },
};

// ══════════════════════════════════════════════════════════════════════
// GRAPH RENDERER
// ══════════════════════════════════════════════════════════════════════
// Every element that shows live state is bound at creation to the function
// that brings it up to date; update() runs them all.
const Graph = {
  root: null,
  edgeGroup: null,   // edges behind the cards
  fgGroup: null,     // the selected chain's edges, drawn over the cards
  nodeGroup: null,
  cards: {},         // 'svc:x' or 'tgt:x' → card <g>
  bindings: [],      // [element, sync(element)]

  bind(el, sync) {
    this.bindings.push([el, sync]);
    return el;
  },

  update() {
    for (const [el, sync] of this.bindings) sync(el);
  },

  render(graph, positions) {
    this.root = $('graph-root');
    this.cards = {};
    this.bindings = [];
    this.edgeGroup = svgEl('g', { id: 'edges' });
    this.nodeGroup = svgEl('g', { id: 'nodes' });
    this.fgGroup = svgEl('g', { id: 'fg' });
    this.root.replaceChildren(this.edgeGroup, this.nodeGroup, this.fgGroup);

    const svcMap = {};
    for (const s of graph.services) svcMap[s.name] = s;
    // A point on the left or right edge of a card: the middle of a row, or the header for row -1.
    const at = (key, row, side) => {
      const p = positions[key];
      return { x: side === 'left' ? p.x : p.x + p.w, y: p.y + (row < 0 ? ANCHOR_Y : rowY(row) + PROBE_H / 2) };
    };
    const out = (ref) => { const [s, p] = splitRef(ref); return at(s, probeRow(svcMap[s], p), 'right'); };
    const curve = (a, b) => bezier(a.x, a.y, b.x, b.y);
    const arc = (a, b) => bracket(a.x, a.y, b.y);

    // Between services: startup order to the header, health dependencies to the probe row.
    for (const svc of graph.services) {
      for (const ref of svc.start_after) {
        if (!svcMap[splitRef(ref)[0]]) continue;
        this.edge(curve(out(ref), at(svc.name, -1, 'left')), 'edge-start-after', 'start_after', ref, svc.name);
      }
      visibleProbes(svc).forEach((probe, row) => {
        for (const ref of (probe.depends_on || [])) {
          const [depSvc, depProbe] = splitRef(ref);
          if (!depProbe || depSvc === svc.name || !svcMap[depSvc]) continue;
          this.edge(curve(out(ref), at(svc.name, row, 'left')), 'edge-depends-on', 'depends_on', ref, `${svc.name}.${probe.name}`);
        }
      });
    }

    // Target edges: configured probes and dependency targets only. Targets
    // share one column, so a dependency between them is a bracket on the left.
    for (const tgt of graph.targets) {
      const key = `target:${tgt.name}`, deps = tgt.depends_on || [];
      deps.forEach((dep, row) => {
        this.edge(arc(at(`target:${dep}`, -1, 'left'), at(key, row, 'left')), 'edge-target-dep', 'target-dep', `target:${dep}`, key);
      });
      tgt.direct_probes.forEach((ref, i) => {
        if (!svcMap[splitRef(ref)[0]]) return;
        this.edge(curve(out(ref), at(key, deps.length + i, 'left')), 'edge-target', 'target', ref, key);
      });
    }

    // Within a service: a bracket on the card's left edge.
    for (const svc of graph.services) {
      visibleProbes(svc).forEach((probe, row) => {
        for (const ref of (probe.depends_on || [])) {
          const [depSvc, depProbe] = splitRef(ref);
          const depRow = depSvc === svc.name ? probeRow(svc, depProbe) : -1;
          if (depRow < 0) continue;
          this.edge(arc(at(svc.name, depRow, 'left'), at(svc.name, row, 'left')), 'intra-arc', 'intra', ref, `${svc.name}.${probe.name}`);
        }
      });
    }

    for (const svc of graph.services) this.renderService(svc, positions[svc.name]);
    for (const tgt of graph.targets) this.renderTarget(tgt, positions[`target:${tgt.name}`]);

    updateView();
    Zoom.fit();
  },

  // Show the selection `ref` and its chain: dim the cards outside it and draw
  // its edges over the cards. Targets count as involved when they select a
  // probe in `targetMatchProbes`.
  highlight(ref, probeSet, targetMatchProbes) {
    if (!this.root) return;
    const involvedSvcs = new Set();
    for (const c of probeSet) involvedSvcs.add(splitRef(c)[0]);
    const involvedTgts = new Set();
    for (const tgt of S.graph.targets) {
      if (tgt.probes.some(c => targetMatchProbes.has(c))) involvedTgts.add(tgt.name);
    }
    const [kind, id] = parseRef(ref);
    if (kind === 'tgt') involvedTgts.add(id);

    const selected = cardOf(ref);
    for (const [key, card] of Object.entries(this.cards)) {
      const [k, name] = parseRef(key);
      card.classList.toggle('selected', key === selected);
      card.classList.toggle('dimmed', !(k === 'tgt' ? involvedTgts : involvedSvcs).has(name));
    }
    this.root.classList.add('focused');

    this.root.querySelectorAll('.edge').forEach(path => {
      const { from, to, type } = path.dataset;
      let show = false;
      if (type === 'start_after') show = probeSet.has(from) && involvedSvcs.has(to);
      else if (type === 'depends_on' || type === 'intra') show = probeSet.has(from) && probeSet.has(to);
      else if (type === 'target') show = probeSet.has(from) && involvedTgts.has(to.slice(7));
      else if (type === 'target-dep') show = involvedTgts.has(from.slice(7)) && involvedTgts.has(to.slice(7));
      (show ? this.fgGroup : this.edgeGroup).appendChild(path);
    });
  },

  clearHighlight() {
    if (!this.root) return;
    for (const card of Object.values(this.cards)) card.classList.remove('selected', 'dimmed');
    this.root.classList.remove('focused');
    this.fgGroup.querySelectorAll('.edge').forEach(path => this.edgeGroup.appendChild(path));
  },

  // An edge from `from` to `to`: a probe 'svc.probe', a service name or
  // 'target:NAME'. It takes its source's state; a stopped source of a live
  // dependent blocks it and shows red.
  edge(d, cls, type, from, to) {
    const end = (e) => e.startsWith('target:') ? targetState(e.slice(7))
      : e.includes('.') ? probeState(...splitRef(e)) : svcState(e);
    const path = svgEl('path', { d, class: `edge ${cls}`, 'data-type': type, 'data-from': from, 'data-to': to });
    this.edgeGroup.appendChild(this.bind(path, el => {
      const src = end(from), dest = end(to);
      const st = src === 'stopped' && dest !== 'stopped' && dest !== 'inactive' ? 'red' : src;
      el.dataset.st = markKind(st);
      el.classList.toggle('edge-flow', st === 'green' && dest !== 'green');
      el.classList.toggle('edge-pulse', st === 'probing' || st === 'pending');
    }));
  },

  // A card for the item `ref` ('svc:x' or 'tgt:x'): its background follows
  // state(), and a two-line header shows the name, then status() beside the
  // item's mark. tip() is the header's tooltip.
  card(ref, p, { cls, data, rx, label, state, status, tip }) {
    const name = parseRef(ref)[1];
    const g = svgEl('g', { class: `card ${cls}`, ...data, transform: `translate(${p.x},${p.y})`, tabindex: 0, role: 'button', 'aria-label': label });
    this.nodeGroup.appendChild(g);   // attached first so text can be measured
    this.cards[ref] = this.bind(g, el => { el.dataset.st = state(); });
    g.addEventListener('contextmenu', (e) => { e.preventDefault(); ContextMenu.showFor(e, ref, g); });
    g.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); Interaction.select(ref); }
    });
    g.appendChild(svgEl('rect', { class: 'card-bg', width: p.w, height: p.h, rx, ry: rx }));
    g.appendChild(svgEl('path', { class: 'card-head', d: `M0,${HEADER_H} V${rx} Q0,0 ${rx},0 H${p.w - rx} Q${p.w},0 ${p.w},${rx} V${HEADER_H} Z` }));
    g.appendChild(this.bind(newSvgMark(14, ANCHOR_Y, 4.5), m => setSvgMark(m, refState(ref))));
    const title = svgEl('text', { x: 26, y: NAME_Y, class: 'svc-header-text' });
    g.appendChild(title);
    fitText(title, name, p.w - 34);
    g.appendChild(this.bind(svgEl('text', { x: 26, y: STATUS_Y, class: 'card-status' }), el => {
      el.dataset.st = refState(ref);
      fitText(el, status(), p.w - 34);
    }));
    const hit = svgEl('rect', { width: p.w, height: HEADER_H, class: 'header-hit' });
    hit.appendChild(this.tip(tip));
    hit.addEventListener('click', () => Interaction.select(ref));
    g.appendChild(hit);
    return g;
  },

  // A card row that selects the item `ref`, with a mark showing mark().
  row(g, p, i, ref, mark, tip, attrs) {
    const cy = rowY(i);
    g.appendChild(this.bind(newSvgMark(14, cy + PROBE_H / 2, 3.5), m => setSvgMark(m, mark())));
    const hit = svgEl('rect', { x: 0, y: cy, width: p.w, height: PROBE_H, class: 'probe-hit', ...attrs });
    hit.appendChild(this.tip(tip));
    hit.addEventListener('click', (e) => { e.stopPropagation(); Interaction.select(ref); });
    return hit;   // appended by the caller after the row's text
  },

  // A tooltip: fixed text, or a function of the live state.
  tip(text) {
    const t = svgEl('title');
    if (typeof text !== 'function') t.textContent = text;
    else this.bind(t, el => { const s = text(); if (el.textContent !== s) el.textContent = s; });
    return t;
  },

  text(g, x, y, cls, text, maxW, attrs) {
    const t = g.appendChild(svgEl('text', { x, y, class: cls, ...attrs }));
    if (maxW) fitText(t, text, maxW); else t.textContent = text;
    return t;
  },

  renderService(svc, p) {
    const name = svc.name;
    const g = this.card(`svc:${name}`, p, {
      cls: 'svc-card', data: { 'data-svc': name }, rx: 6, label: `Service ${name}`,
      state: () => svcState(name),
      status: () => svcStatusText(name),
      tip: () => {
        const rec = S.services[name] || {};
        return [`${name}: ${svcStatusText(name)}`, rec.runtime && rec.runtime !== 'running' ? `container ${rec.runtime}` : '', rec.runtime_detail || '']
          .filter(Boolean).join('\n');
      },
    });
    // A stopped service's probes and their dependency marks show as stopped.
    const off = () => svcState(name) === 'stopped';

    visibleProbes(svc).forEach((probe, i) => {
      const ref = `${name}.${probe.name}`, mid = rowY(i) + PROBE_H / 2;
      const hit = this.row(g, p, i, `probe:${ref}`, () => effProbeState(name, probe.name), () => {
        const ps = effProbeState(name, probe.name), reason = probeReason(name, probe.name);
        return `${ref}: ${STATE_WORD[ps] || ps}${reason ? ` (${reason})` : ''}${probe.readiness === false ? `\n${TARGET_PROBE_HINT}` : ''}`;
      }, { 'data-probe-hit': ref });
      this.text(g, 26, mid + 4, probe.readiness === false ? 'probe-text event-only' : 'probe-text', probe.name);

      // Cross-service dependency marks, labelled when they fit.
      const crossDeps = (probe.depends_on || []).filter(d => splitRef(d)[0] !== name);
      const labels = crossDeps.map(refLabel);
      const available = p.w - 8 - (26 + probe.name.length * CHAR_W + 10);
      const showLabels = labels.reduce((s, l) => s + l.length * CHAR_W + 14, 0) < available;
      let dx = p.w - 8;
      for (let di = crossDeps.length - 1; di >= 0; di--) {
        if (showLabels) {
          this.text(g, dx, mid + 4, 'probe-dep-label', labels[di], 0, { 'text-anchor': 'end' });
          dx -= labels[di].length * CHAR_W + 8;
        }
        const [ds, dp] = splitRef(crossDeps[di]);
        g.appendChild(this.bind(newSvgMark(dx, mid, 2.8), m => setSvgMark(m, off() ? 'stopped' : depState(effProbeState(ds, dp)))));
        dx -= 10;
      }
      g.appendChild(hit);
    });
  },

  renderTarget(tgt, p) {
    const name = tgt.name;
    const g = this.card(`tgt:${name}`, p, {
      cls: 'target-card', data: { 'data-target': name }, rx: 10, label: `Target ${name}`,
      state: () => targetState(name),
      status: () => targetStatusText(name),
      tip: () => `${name}: ${targetStatusText(name)}`,
    });
    // Each row shows whether it blocks the target; all show stopped while it is inactive.
    const blocks = (st) => () => {
      const ts = targetState(name);
      return ts === 'inactive' || ts === 'stopped' ? 'stopped' : depState(st());
    };
    let i = 0;
    for (const dep of (tgt.depends_on || [])) {
      const mid = rowY(i) + PROBE_H / 2;
      const hit = this.row(g, p, i++, `tgt:${dep}`, blocks(() => targetState(dep)), `target ${dep}`);
      g.appendChild(svgEl('rect', { class: 'target-badge-bg', x: 24, y: mid - 7, width: 28, height: 14, rx: 2 }));
      this.text(g, 38, mid + 4, 'target-badge', 'TGT', 0, { 'text-anchor': 'middle' });
      this.text(g, 58, mid + 4, 'probe-text', dep, p.w - 64);
      g.appendChild(hit);
    }
    for (const ref of tgt.direct_probes) {
      const mid = rowY(i) + PROBE_H / 2;
      const hit = this.row(g, p, i++, probeItem(ref), blocks(() => effProbeState(...splitRef(ref))), ref);
      this.text(g, 26, mid + 4, 'probe-text', refLabel(ref), p.w - 34);
      g.appendChild(hit);
    }
  },
};

// ══════════════════════════════════════════════════════════════════════
// ZOOM AND PAN
// ══════════════════════════════════════════════════════════════════════
const Zoom = {
  apply() {
    const { x, y, scale } = S.transform;
    $('graph-root').setAttribute('transform', `translate(${x},${y}) scale(${scale})`);
    $('zoom-level').textContent = `${Math.round(scale * 100)}%`;
  },

  fit() {
    if (!S.layout) return;
    let minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity;
    for (const p of Object.values(S.layout)) {
      minX = Math.min(minX, p.x); minY = Math.min(minY, p.y);
      maxX = Math.max(maxX, p.x + p.w); maxY = Math.max(maxY, p.y + p.h);
    }
    const svg = $('graph-svg');
    const sw = svg.clientWidth, sh = svg.clientHeight;
    if (!sw || !sh) return;
    // Keep clear of the zoom controls (top) and the legend (bottom).
    const padX = 24, padTop = 44, padBottom = 40;
    const scale = Math.max(ZOOM_MIN, Math.min((sw - 2 * padX) / (maxX - minX), (sh - padTop - padBottom) / (maxY - minY), 1.25));
    const cx = (minX + maxX) / 2, cy = (minY + maxY) / 2;
    S.transform = { x: sw / 2 - cx * scale, y: padTop + (sh - padTop - padBottom) / 2 - cy * scale, scale };
    S.userMoved = false;
    this.apply();
  },

  // Zoom by a factor around a point in SVG pixels (default: the view centre).
  by(factor, mx, my) {
    const svg = $('graph-svg');
    if (mx === undefined) { mx = svg.clientWidth / 2; my = svg.clientHeight / 2; }
    const old = S.transform.scale;
    const scale = Math.max(ZOOM_MIN, Math.min(ZOOM_MAX, old * factor));
    S.transform.x = mx - (mx - S.transform.x) * (scale / old);
    S.transform.y = my - (my - S.transform.y) * (scale / old);
    S.transform.scale = scale;
    S.userMoved = true;
    this.apply();
  },

  init() {
    const svg = $('graph-svg');
    let dragging = false, dragStart = { x: 0, y: 0 };

    // Ctrl/Cmd + wheel zooms; a plain wheel or trackpad scroll pans.
    svg.addEventListener('wheel', (e) => {
      e.preventDefault();
      if (e.ctrlKey || e.metaKey) {
        const rect = svg.getBoundingClientRect();
        this.by(e.deltaY < 0 ? 1.08 : 0.93, e.clientX - rect.left, e.clientY - rect.top);
      } else {
        S.transform.x -= e.shiftKey ? e.deltaY : e.deltaX;
        S.transform.y -= e.shiftKey ? 0 : e.deltaY;
        S.userMoved = true;
        this.apply();
      }
    }, { passive: false });

    svg.addEventListener('mousedown', (e) => {
      if (e.button !== 0) return;
      if (e.target === svg || e.target.id === 'graph-root' || e.target.closest('#edges')) {
        dragging = true;
        dragStart = { x: e.clientX - S.transform.x, y: e.clientY - S.transform.y };
      }
    });
    window.addEventListener('mousemove', (e) => {
      if (!dragging) return;
      S.transform.x = e.clientX - dragStart.x;
      S.transform.y = e.clientY - dragStart.y;
      S.userMoved = true;
      this.apply();
    });
    window.addEventListener('mouseup', () => { dragging = false; });

    svg.addEventListener('click', (e) => {
      if (e.target === svg || e.target.id === 'graph-root') Interaction.clearSelection();
    });
    svg.addEventListener('contextmenu', (e) => {
      if (e.target.closest('.card')) return;
      e.preventDefault();
      ContextMenu.show(e, 'all targets', Actions.all());
    });

    $('zoom-in').addEventListener('click', () => this.by(ZOOM_STEP));
    $('zoom-out').addEventListener('click', () => this.by(1 / ZOOM_STEP));
    $('zoom-fit').addEventListener('click', () => this.fit());

    // Refit when the graph area changes size, unless the user moved the view.
    new ResizeObserver(() => { if (!S.userMoved) this.fit(); }).observe($('center'));
  },
};

// ══════════════════════════════════════════════════════════════════════
// TREE (LEFT PANEL)
// ══════════════════════════════════════════════════════════════════════
const Tree = {
  expanded: new Set(),   // keys of open rows: 'svc:x' and 'tgt:x'

  // A row for the item `ref`. `key` identifies the row: a target's children
  // are items that also have rows of their own.
  row({ key, ref, cls, chevron, label, badge, title }) {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = `tree-node${cls ? ` ${cls}` : ''}`;
    b.dataset.key = key;
    b.dataset.ref = ref;
    const chev = chevron === undefined ? '' : chevron === null ? '<span class="chevron-space"></span>'
      : `<span class="chevron${chevron ? ' open' : ''}" aria-hidden="true">&#9654;</span>`;
    b.innerHTML = `${chev}${markHtml(refState(ref), ref)}<span class="label">${escHtml(label)}</span>`
      + `${badge ? `<span class="type-badge">${badge}</span>` : ''}<span class="reason-text" data-note-ref="${escHtml(ref)}"></span>`;
    if (title) b.title = title;
    if (typeof chevron === 'boolean') b.setAttribute('aria-expanded', String(chevron));
    return b;
  },

  render() {
    if (!S.graph) return;
    const active = document.activeElement;
    const focusKey = active?.closest?.('#left-panel') ? active.dataset.key : null;
    const st = $('service-tree'), tt = $('target-tree');
    st.replaceChildren();
    tt.replaceChildren();

    for (const svc of S.graph.services) {
      const key = `svc:${svc.name}`, open = this.expanded.has(key);
      st.appendChild(this.row({ key, ref: key, chevron: open, label: svc.name }));
      const list = document.createElement('div');
      list.className = `tree-probes${open ? '' : ' collapsed'}`;
      for (const probe of visibleProbes(svc)) {
        const ref = `probe:${svc.name}.${probe.name}`;
        list.appendChild(this.row({ key: ref, ref, cls: 'probe-node', label: probe.name,
          title: probe.readiness === false ? TARGET_PROBE_HINT : '' }));
      }
      st.appendChild(list);
    }

    for (const tgt of S.graph.targets) {
      const key = `tgt:${tgt.name}`, open = this.expanded.has(key);
      const deps = tgt.depends_on || [];
      const hasChildren = tgt.direct_probes.length > 0 || deps.length > 0;
      tt.appendChild(this.row({ key, ref: key, cls: 'target-node', chevron: hasChildren ? open : null, label: tgt.name }));
      if (!hasChildren) continue;
      const children = document.createElement('div');
      children.className = `tree-probes${open ? '' : ' collapsed'}`;
      for (const dep of deps) {
        children.appendChild(this.row({ key: `${key}>tgt:${dep}`, ref: `tgt:${dep}`, cls: 'probe-node target-node', label: dep, badge: 'TGT' }));
      }
      for (const probe of tgt.direct_probes) {
        const ref = probeItem(probe);
        children.appendChild(this.row({ key: `${key}>${ref}`, ref, cls: 'probe-node', label: refLabel(probe) }));
      }
      tt.appendChild(children);
    }

    this.selectedRow()?.classList.add('selected');
    if (focusKey) document.querySelector(`#left-panel [data-key="${CSS.escape(focusKey)}"]`)?.focus();
    syncDomMarks($('left-panel'));
  },

  // The selection's own row; a target lists items that also have one. A
  // service's row stands for its ready probe, which has no row of its own.
  selectedRow() {
    if (!S.selection) return null;
    const [kind, id] = parseRef(S.selection);
    const key = kind === 'probe' ? probeItem(id) : S.selection;
    return document.querySelector(`#left-panel [data-key="${CSS.escape(key)}"]`);
  },

  // Open the rows of the services and targets involved in the selection.
  syncSelection(probeSet) {
    if (probeSet) {
      this.expanded = new Set();
      for (const c of probeSet) this.expanded.add(`svc:${splitRef(c)[0]}`);
      for (const tgt of S.graph.targets) {
        if (tgt.probes.some(c => probeSet.has(c))) this.expanded.add(`tgt:${tgt.name}`);
      }
    }
    this.render();
    this.selectedRow()?.scrollIntoView({ block: 'nearest' });
  },

  init() {
    const panel = $('left-panel');
    // A click selects a row, which opens the rows involved; on the selected
    // row it opens or closes that row instead. The second click of a
    // double-click does nothing, so a double-clicked row stays open.
    panel.addEventListener('click', (e) => {
      const row = e.target.closest('.tree-node');
      if (!row) return;
      const key = row.dataset.key;
      if (key === S.selection && row.hasAttribute('aria-expanded')) {
        if (e.detail > 1) return;
        if (!this.expanded.delete(key)) this.expanded.add(key);
        this.render();
      } else {
        Interaction.select(row.dataset.ref);
      }
    });
    panel.addEventListener('contextmenu', (e) => {
      const row = e.target.closest('.tree-node');
      if (!row) return;
      e.preventDefault();
      ContextMenu.showFor(e, row.dataset.ref, row);
    });
  },
};

// ══════════════════════════════════════════════════════════════════════
// EVENTS (RIGHT PANEL)
// ══════════════════════════════════════════════════════════════════════
const BADGE = { service: 'SVC', probe_state: 'PRB', probe: 'ATT', target: 'TGT', op: 'CMD', message: 'MSG' };

const Events = {
  follow: true,   // keep the newest event in view; off while the user reads further up

  append(ev) {
    const list = $('event-list');
    const item = this.createRow(ev, false);
    list.appendChild(item);
    while (list.children.length > MAX_EVENTS) list.firstChild.remove();
    this.applyFilter([item]);
    if (this.follow) this.scrollToEnd();
    else if (!item.hidden) $('new-events-btn').hidden = false;
  },

  // Replace the list with the server's recent history (WS snapshot).
  replace(events) {
    const frag = document.createDocumentFragment();
    for (const ev of events.slice(-MAX_EVENTS)) frag.appendChild(this.createRow(ev, true));
    $('event-list').replaceChildren(frag);
    this.applyFilter();
    this.scrollToEnd();
  },

  scrollToEnd() {
    const list = $('event-list');
    list.scrollTop = list.scrollHeight;
    this.follow = true;
    $('new-events-btn').hidden = true;
  },

  indicator(ev) {
    const d = ev.data || {};
    if (ev.category === 'message') return '<span class="ind info" aria-hidden="true">i</span>';
    if (ev.category === 'op') {
      if (d.result === undefined || d.result === null) return '<span class="ind run" title="started">&#9656;</span>';
      return d.result === 'ok' ? '<span class="ind ok" title="ok">&#10003;</span>' : `<span class="ind fail" title="${escHtml(d.result)}">&#10005;</span>`;
    }
    if (ev.category === 'probe') {
      return d.result === 'ok' ? '<span class="ind ok" title="ok">&#10003;</span>' : '<span class="ind fail" title="failed">&#10005;</span>';
    }
    const st = d.display_state || d.state;
    return st ? `<span class="ind">${markHtml(st)}</span>` : '<span class="ind"></span>';
  },

  // A row, or a row and its hidden detail lines in a wrapper.
  createRow(ev, replayed) {
    const row = document.createElement('div');
    row.className = `event-row${replayed ? ' replayed' : ''}`;
    row.dataset.category = ev.category;
    row.dataset.entity = ev.entity || '';
    row.dataset.level = ev.level || 'info';

    const ts = new Date(ev.ts).toLocaleTimeString('en-GB', { hour12: false, hour: '2-digit', minute: '2-digit', second: '2-digit' });
    const badge = BADGE[ev.category] || ev.category;
    row.dataset.searchtext = `${ts} ${badge} ${ev.category} ${ev.entity || ''} ${ev.summary || ''}`.toLowerCase();
    const hasDetail = ev.detail && ev.detail.length > 0;
    row.innerHTML = `<span class="ts">${ts}</span><span class="badge badge-${escHtml(ev.category)}">${escHtml(badge)}</span>`
      + `${this.indicator(ev)}<span class="summary">${escHtml(ev.summary)}</span>`
      + (hasDetail ? '<button type="button" class="expand-btn" aria-expanded="false" title="Show detail">+</button>' : '');
    if (!hasDetail) return row;

    const detail = document.createElement('div');
    detail.className = 'event-detail';
    detail.textContent = ev.detail.join('\n');
    const wrapper = document.createElement('div');
    wrapper.append(row, detail);
    return wrapper;
  },

  // Show the items that pass the verbose toggle and the search text.
  applyFilter(items = $('event-list').children) {
    const verbose = $('event-verbose').checked;
    const search = $('event-search').value.toLowerCase();
    for (const item of items) {
      const row = item.classList.contains('event-row') ? item : item.querySelector('.event-row');
      item.hidden = !((verbose || row.dataset.level !== 'debug') && (!search || row.dataset.searchtext.includes(search)));
    }
  },

  init() {
    const list = $('event-list');
    list.addEventListener('click', (e) => {
      const btn = e.target.closest('.expand-btn');
      if (btn) {
        const open = btn.parentElement.nextElementSibling.classList.toggle('open');
        btn.textContent = open ? '−' : '+';
        btn.setAttribute('aria-expanded', String(open));
        return;
      }
      const row = e.target.closest('.event-row');
      const ref = row && eventItem(row.dataset.category, row.dataset.entity);
      if (!ref) return;
      Interaction.select(ref);
      const card = Graph.cards[cardOf(ref)];
      if (card) replayAnimation(card, 'flash');
    });
    list.addEventListener('scroll', () => {
      this.follow = list.scrollTop + list.clientHeight >= list.scrollHeight - 10;
      if (this.follow) $('new-events-btn').hidden = true;
    });
    $('new-events-btn').addEventListener('click', () => this.scrollToEnd());
    $('event-verbose').addEventListener('change', () => this.applyFilter());
    $('event-search').addEventListener('input', () => this.applyFilter());
    $('event-clear').addEventListener('click', () => {
      list.replaceChildren();
      $('new-events-btn').hidden = true;
    });
  },
};

// ══════════════════════════════════════════════════════════════════════
// INTERACTION (selection)
// ══════════════════════════════════════════════════════════════════════
const Interaction = {
  depForward: {},   // probe → [probes it depends on or starts after]
  depReverse: {},   // probe → [probes that depend on it or start after it]

  buildIndex(graph) {
    this.depForward = {};
    this.depReverse = {};
    for (const svc of graph.services) {
      for (const probe of svc.probes) {
        const key = `${svc.name}.${probe.name}`;
        this.depForward[key] = (probe.depends_on || []).slice();
        for (const dep of (probe.depends_on || [])) (this.depReverse[dep] = this.depReverse[dep] || []).push(key);
      }
      for (const saProbe of (svc.start_after || [])) {
        for (const probe of svc.probes) {
          const key = `${svc.name}.${probe.name}`;
          this.depForward[key].push(saProbe);
          (this.depReverse[saProbe] = this.depReverse[saProbe] || []).push(key);
        }
      }
    }
  },

  // Every probe reachable from `seeds` along `edges`.
  reach(seeds, edges) {
    const seen = new Set();
    const visit = (p) => {
      if (seen.has(p)) return;
      seen.add(p);
      for (const next of (edges[p] || [])) visit(next);
    };
    seeds.forEach(visit);
    return seen;
  },

  // Select an item: highlight the probes it needs and, for a service or a
  // probe, those that need it; open its rows in the tree and inspect it.
  select(ref) {
    if (!S.graph) return;
    const [kind, id] = parseRef(ref);
    const seeds = kind === 'svc' ? svcByName(id)?.probes.map(p => `${id}.${p.name}`)
      : kind === 'tgt' ? tgtByName(id)?.probes : [id];
    if (!seeds) return;
    S.selection = ref;
    const chain = this.reach(seeds, this.depForward);
    if (kind !== 'tgt') this.reach(seeds, this.depReverse).forEach(p => chain.add(p));
    Graph.highlight(ref, chain, kind === 'tgt' ? chain : new Set(seeds));
    Tree.syncSelection(chain);
    Inspector.show();
  },

  clearSelection() {
    S.selection = null;
    Graph.clearHighlight();
    Tree.syncSelection(null);
    Inspector.hide();
  },
};

// ══════════════════════════════════════════════════════════════════════
// ACTIONS — shared by the context menu and the inspector
// ══════════════════════════════════════════════════════════════════════
const Actions = {
  service(name) {
    const item = (op, label, danger) => ({ id: op, label, danger, run: () => API.run(op, 'service', name) });
    return [item('start', 'Start'), item('stop', 'Stop', true), item('restart', 'Restart'), { sep: true }, item('reprobe', 'Reprobe')];
  },
  target(name) {
    const item = (op, label) => ({ id: op, label, run: () => API.run(op, 'target', name) });
    return [item('converge', 'Converge'), item('reprobe', 'Reprobe')];
  },
  all() {
    const items = (S.graph?.targets || []).map(t => ({ id: `converge:${t.name}`, label: `Converge ${t.name}`, run: () => API.run('converge', 'target', t.name) }));
    if (items.length) items.push({ sep: true });
    items.push({ id: 'reprobe-all', label: 'Reprobe all', run: () => API.run('reprobe', null, 'all') });
    return items;
  },
};

// ══════════════════════════════════════════════════════════════════════
// INSPECTOR (top of the right panel)
// ══════════════════════════════════════════════════════════════════════
const Inspector = {
  detail: null,     // { ref, data, error } fetched for the current selection
  seq: 0,
  timer: null,
  actions: [],

  show() {
    $('inspector').hidden = false;
    if (this.detail?.ref !== S.selection) this.detail = null;
    this.render();
    clearTimeout(this.timer);
    this.fetch();
  },

  hide() {
    $('inspector').hidden = true;
    this.detail = null;
    this.seq++;
  },

  schedule() {
    if (!S.selection) return;
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.fetch(), 250);
  },

  // Does this WS event change what the inspector shows?
  relevant(ev) {
    if (!S.selection) return false;
    if (ev.category === 'op') return ev.data?.result !== undefined && ev.data?.result !== null;
    const [kind, id] = parseRef(S.selection);
    const svc = splitRef(ev.entity || '')[0];
    if (kind === 'tgt') {
      const tgt = tgtByName(id);
      if (ev.category === 'target') return ev.entity === id || (tgt?.depends_on || []).includes(ev.entity);
      return (tgt?.probes || []).some(p => splitRef(p)[0] === svc);
    }
    return svc === splitRef(id)[0];
  },

  async fetch() {
    const ref = S.selection;
    if (!ref) return;
    const seq = ++this.seq;
    const [kind, id] = parseRef(ref);
    const url = kind === 'tgt'
      ? `/api/target/${encodeURIComponent(id)}`
      : `/api/service/${encodeURIComponent(splitRef(id)[0])}`;
    const { body, error } = await request(url);
    if (seq !== this.seq || ref !== S.selection) return;
    this.detail = { ref, data: error ? null : body, error };
    this.render();
  },

  render() {
    if (!S.selection) return;
    const body = $('insp-body');
    const focused = body.contains(document.activeElement) ? document.activeElement.dataset.fk : null;
    const d = this.detail?.ref === S.selection ? this.detail : null;
    const [kind, id] = parseRef(S.selection);
    $('insp-title').textContent = id;
    $('insp-kind').textContent = KIND_WORD[kind];

    let html;
    if (kind === 'svc') html = this.serviceHtml(id, d?.data);
    else if (kind === 'probe') html = this.probeHtml(id, d?.data);
    else html = this.targetHtml(id, d?.data);
    if (!d) html += '<p class="insp-note">Loading details…</p>';
    else if (d.error) html += `<p class="insp-note error">Could not load details: ${escHtml(d.error)}</p>`;
    body.innerHTML = html;
    $('insp-mark').dataset.ref = S.selection;
    Op.syncBusy();
    syncDomMarks($('inspector'));
    if (focused) body.querySelector(`[data-fk="${CSS.escape(focused)}"]`)?.focus();
  },

  stateHtml(st, reasons) {
    const list = (reasons || []).filter(Boolean);
    let text = `<span class="word">${escHtml(STATE_WORD[st] || st)}</span>`;
    if (list.length === 1) text += `: ${escHtml(list[0])}`;
    else if (list.length > 1) text += `<ul>${list.map(r => `<li>${escHtml(r)}</li>`).join('')}</ul>`;
    return `<div class="insp-state st-${markKind(st)}">${text}</div>`;
  },

  actionsHtml(items, caption) {
    this.actions = items.filter(a => !a.sep);
    const buttons = this.actions.map((a, i) =>
      `<button type="button" class="btn${a.danger ? ' danger' : ''}" data-action="${i}" data-fk="action:${a.id}">${escHtml(a.label)}</button>`).join('');
    return `<div class="insp-actions">${caption ? `<span class="caption">${escHtml(caption)}</span>` : ''}${buttons}</div>`;
  },

  chip(ref, label) {
    return `<button type="button" class="chip" data-goto="${escHtml(ref)}" data-fk="goto:${escHtml(ref)}">${markHtml(refState(ref), ref)}${escHtml(label ?? parseRef(ref)[1])}</button>`;
  },
  probeChip(ref) { return this.chip(probeItem(ref), ref); },
  chips(html) { return html.length ? `<div class="chips">${html.join('')}</div>` : '<span class="none">none</span>'; },
  kv(rows) {
    return `<dl class="kv">${rows.filter(Boolean).map(([k, v]) => `<dt>${escHtml(k)}</dt><dd>${v}</dd>`).join('')}</dl>`;
  },

  // Services that this one waits for or whose health it follows.
  upstream(svc) {
    const out = new Set();
    for (const ref of svc.start_after) out.add(splitRef(ref)[0]);
    for (const p of svc.probes) for (const ref of (p.depends_on || [])) out.add(splitRef(ref)[0]);
    out.delete(svc.name);
    return [...out];
  },
  downstream(name) {
    const out = new Set();
    for (const svc of S.graph.services) {
      if (svc.name !== name && this.upstream(svc).includes(name)) out.add(svc.name);
    }
    return [...out];
  },
  targetsUsing(svcName) {
    return S.graph.targets.filter(t => t.direct_probes.some(r => splitRef(r)[0] === svcName)).map(t => t.name);
  },

  serviceHtml(name, d) {
    const svc = svcByName(name);
    const rec = S.services[name] || {};
    const st = svcState(name);
    const runtime = rec.runtime || d?.runtime || 'unknown';
    const detail = d?.runtime_detail ?? rec.runtime_detail;
    let html = this.stateHtml(svcMarkState(name), st === 'red' ? [d?.reason ?? svcReason(name)] : []);
    html += this.actionsHtml(Actions.service(name));
    html += this.kv([
      ['Runtime', escHtml(runtime) + (detail ? ` <span class="none">(${escHtml(detail)})</span>` : '')],
      d?.container && ['Container', escHtml(d.container)],
      ['Starts after', this.chips((svc?.start_after || []).map(r => this.probeChip(r)))],
      ['Depends on', this.chips(this.upstream(svc).map(s => this.chip(`svc:${s}`)))],
      ['Needed by', this.chips(this.downstream(name).map(s => this.chip(`svc:${s}`)))],
      ['Targets', this.chips(this.targetsUsing(name).map(t => this.chip(`tgt:${t}`)))],
    ]);
    const probes = svc?.probes || [];
    const items = probes.map(p => this.probeItemHtml(name, p, d?.probes?.[p.name])).join('');
    html += `<div class="insp-section"><h3>Probes</h3><div class="probe-list">${items}</div></div>`;
    return html;
  },

  probeItemHtml(svcName, probe, pd) {
    const ref = `${svcName}.${probe.name}`;
    const st = effProbeState(svcName, probe.name);
    const meta = [pd?.probe_type || probe.probe_type, fmtMs(pd?.probe_ms), probe.readiness === false ? 'event only' : '']
      .filter(Boolean).join(', ');
    let html = `<div class="probe-item"><div class="row">${this.chip(`probe:${ref}`, probe.name)}<span class="meta">${escHtml(meta)}</span></div>`;
    if (st !== 'green' && st !== 'stopped') {
      const why = [probeReason(svcName, probe.name) || pd?.reason || STATE_WORD[st], pd?.blocked_by ? `blocked by ${pd.blocked_by}` : '']
        .filter(Boolean).join('; ');
      html += `<div class="why${st === 'red' ? ' red' : ''}">${escHtml(why)}</div>`;
    }
    if (pd?.error && st !== 'green') html += `<div class="code err">${escHtml(pd.error)}</div>`;
    if (pd?.log) html += `<div class="code"><span class="label">matched: </span>${escHtml(pd.log)}</div>`;
    return html + '</div>';
  },

  probeHtml(ref, d) {
    const [svcName, probeName] = splitRef(ref);
    const svc = svcByName(svcName);
    const probe = svc?.probes.find(p => p.name === probeName) || {};
    const pd = d?.probes?.[probeName];
    const st = effProbeState(svcName, probeName);
    const reason = st === 'green' ? null : (probeReason(svcName, probeName) || pd?.reason);
    let html = this.stateHtml(st, reason ? [reason] : []);
    html += this.actionsHtml(Actions.service(svcName), `Actions for service ${svcName}`);

    // Probes whose health follows this one (not the service's own `ready` roll-up),
    // services that start after it, and targets that select it.
    const neededBy = [];
    for (const s of S.graph.services) {
      for (const p of s.probes) {
        if ((p.depends_on || []).includes(ref) && !(s.name === svcName && p.name === 'ready')) neededBy.push(`${s.name}.${p.name}`);
      }
    }
    const starts = S.graph.services.filter(s => s.start_after.includes(ref)).map(s => s.name);
    const targets = S.graph.targets.filter(t => t.direct_probes.includes(ref)).map(t => t.name);
    html += this.kv([
      ['Service', this.chip(`svc:${svcName}`)],
      ['Type', escHtml(pd?.probe_type || probe.probe_type || 'unknown')],
      ['Readiness', probe.readiness === false ? 'event only (not part of ready)' : probeName === 'ready' ? 'service readiness' : 'part of ready'],
      pd?.probe_ms !== undefined && ['Last check', `took ${escHtml(fmtMs(pd.probe_ms))}`],
      pd?.blocked_by && ['Blocked by', this.probeChip(pd.blocked_by)],
      ['Depends on', this.chips((probe.depends_on || []).map(r => this.probeChip(r)))],
      ['Needed by', this.chips([
        ...neededBy.map(r => this.probeChip(r)),
        ...starts.map(s => this.chip(`svc:${s}`, `${s} (start)`)),
        ...targets.map(t => this.chip(`tgt:${t}`)),
      ])],
    ]);
    if (pd?.error) html += `<div class="insp-section"><h3>Last error</h3><div class="code${st === 'green' ? '' : ' err'}">${escHtml(pd.error)}</div></div>`;
    if (pd?.log) html += `<div class="insp-section"><h3>Matched log line</h3><div class="code">${escHtml(pd.log)}</div></div>`;
    return html;
  },

  targetHtml(name, d) {
    const tgt = tgtByName(name);
    const st = targetState(name);
    const reasons = st === 'red' ? (d?.reasons?.length ? d.reasons : [S.targets[name]?.reason]) : [];
    let html = this.stateHtml(st, reasons);
    html += this.actionsHtml(Actions.target(name));
    html += this.kv([
      ['Depends on', this.chips((tgt?.depends_on || []).map(t => this.chip(`tgt:${t}`)))],
      ['Probes', this.chips((tgt?.direct_probes || []).map(r => this.probeChip(r)))],
    ]);
    // Services the target needs, in graph order; the server adds their reasons.
    const needed = new Set((tgt?.probes || []).map(p => splitRef(p)[0]));
    const rows = S.graph.services.filter(s => needed.has(s.name)).map(s => {
      const why = svcState(s.name) === 'red' ? (d?.services?.[s.name]?.reason || svcReason(s.name) || '') : '';
      return `<div class="svc-row">${this.chip(`svc:${s.name}`)}${why ? `<span class="why" title="${escHtml(why)}">${escHtml(why)}</span>` : ''}</div>`;
    }).join('');
    html += `<div class="insp-section"><h3>Services</h3>${rows || '<span class="none">none</span>'}</div>`;
    return html;
  },

  init() {
    $('insp-body').addEventListener('click', (e) => {
      const act = e.target.closest('[data-action]');
      if (act) { this.actions[Number(act.dataset.action)]?.run(); return; }
      const go = e.target.closest('[data-goto]');
      if (go) Interaction.select(go.dataset.goto);
    });
    $('insp-close').addEventListener('click', () => Interaction.clearSelection());
    $('insp-collapse').addEventListener('click', () => {
      const collapsed = $('inspector').classList.toggle('collapsed');
      $('insp-collapse').setAttribute('aria-expanded', String(!collapsed));
      $('insp-collapse').title = collapsed ? 'Expand the inspector' : 'Collapse the inspector';
    });
  },
};

// ══════════════════════════════════════════════════════════════════════
// OPERATION INDICATOR AND BUSY STATE
// ══════════════════════════════════════════════════════════════════════
// The header shows this page's request until its response arrives, else
// the operation the server reports running, else the last result. Each
// input below sets one of these and calls render(), which derives the rest.
const Op = {
  request: null,   // { label, since }: this page's request awaiting its response
  server: null,    // { label, since }: the server's running operation, per the event stream
  last: null,      // { label, result, ms }: result null when the outcome was not seen
  tickTimer: null,

  current() { return this.request || this.server; },

  // A snapshot names the operation running at the end of its history; its
  // completion arrives as a later event. When it names none, an operation
  // shown as running ended while this page was not listening.
  fromSnapshot(label, since) {
    if (!label && this.server) this.last = { label: this.server.label, result: null, ms: null };
    this.server = label ? { label, since: since ?? Date.now() } : null;
    this.render();
  },

  onEvent(ev) {
    const d = ev.data || {};
    const label = [d.op, d.scope].filter(Boolean).join(' ');
    if (d.result === undefined || d.result === null) {
      this.server = { label, since: ev.ts ?? Date.now() };
    } else {
      this.server = null;
      this.last = { label, result: d.result, ms: d.duration_ms };
    }
    this.render();
  },

  requested(label) {
    this.request = { label, since: Date.now() };
    this.render();
  },

  // This page's request was answered with `res`, or refused (null) because
  // another operation holds the server; the event stream says which. A
  // response also ends that operation should its completion event lag.
  answered(label, res) {
    this.request = null;
    if (res) {
      this.last = { label, result: res.result, ms: res.duration_ms };
      if (this.server?.label === label) this.server = null;
    }
    this.render();
  },

  render() {
    const el = $('op-status');
    const text = $('op-text'), icon = el.querySelector('.op-icon');
    const cur = this.current();
    if (cur) {
      el.className = 'running';
      icon.textContent = '';
      text.textContent = `Running ${cur.label}`;
    } else if (this.last) {
      const { label, result, ms } = this.last;
      const ok = result === 'ok';
      el.className = result ? (ok ? 'ok' : 'failed') : 'idle';
      icon.textContent = result ? (ok ? '✓' : '✕') : '';
      text.textContent = !result ? `Last: ${label} finished`
        : ok ? `Last: ${label} ok${ms ? ` in ${fmtMs(ms)}` : ''}`
        : `Last: ${label} ${result}${ms ? ` after ${fmtMs(ms)}` : ''}`;
    } else {
      el.className = 'idle';
      icon.textContent = '';
      text.textContent = 'No operation running';
    }
    el.title = text.textContent;
    if (cur && !this.tickTimer) this.tickTimer = setInterval(() => this.renderTime(), 1000);
    if (!cur && this.tickTimer) {
      clearInterval(this.tickTimer);
      this.tickTimer = null;
    }
    this.renderTime();
    this.syncBusy();
  },

  renderTime() {
    const cur = this.current();
    $('op-time').textContent = cur ? `${Math.floor((Date.now() - cur.since) / 1000)}s` : '';
  },

  flash() { replayAnimation($('op-status'), 'flash'); },

  // Disable the action buttons on the page while an operation runs.
  syncBusy() {
    const cur = this.current(), busy = !!cur;
    document.body.classList.toggle('busy', busy);
    const why = busy ? `Wait: ${cur.label} is running` : '';
    document.querySelectorAll('#insp-body [data-action], #context-menu [data-action]').forEach(b => {
      b.disabled = busy;
      b.title = why;
    });
    const note = document.querySelector('#context-menu .menu-busy');
    if (note) { note.hidden = !busy; note.textContent = why; }
  },
};

// ══════════════════════════════════════════════════════════════════════
// CONTEXT MENU
// ══════════════════════════════════════════════════════════════════════
const ContextMenu = {
  el: $('context-menu'),
  opener: null,
  items: [],

  // The actions for an item: a target's, or those of the service an item belongs to.
  showFor(e, ref, opener) {
    const [kind, id] = parseRef(ref);
    if (kind === 'tgt') this.show(e, `target ${id}`, Actions.target(id), opener);
    else this.show(e, `service ${splitRef(id)[0]}`, Actions.service(splitRef(id)[0]), opener);
  },

  show(e, title, items, opener) {
    this.opener = opener || document.activeElement;
    this.items = items.filter(i => !i.sep);
    let n = 0;
    this.el.innerHTML = `<div class="menu-title">${escHtml(title)}</div><div class="menu-busy" hidden></div>` + items.map(item => item.sep
      ? '<div class="menu-sep" role="separator"></div>'
      : `<button type="button" class="menu-item" role="menuitem" data-action="${n++}">${escHtml(item.label)}</button>`).join('');
    this.el.hidden = false;
    Op.syncBusy();

    // Keyboard-opened menus (ContextMenu key, Shift+F10) have no pointer position.
    let x = e.clientX, y = e.clientY;
    if (!x && !y && this.opener?.getBoundingClientRect) {
      const r = this.opener.getBoundingClientRect();
      x = r.left + 16; y = r.top + Math.min(r.height, 24);
    }
    const w = this.el.offsetWidth, h = this.el.offsetHeight;
    this.el.style.left = `${Math.max(4, Math.min(x, window.innerWidth - w - 4))}px`;
    this.el.style.top = `${Math.max(4, Math.min(y, window.innerHeight - h - 4))}px`;
    const first = this.el.querySelector('.menu-item:not(:disabled)');
    if (first) first.focus({ preventScroll: true });
  },

  isOpen() { return !this.el.hidden; },

  hide(restoreFocus) {
    if (this.el.hidden) return;
    this.el.hidden = true;
    if (restoreFocus && this.opener?.focus) this.opener.focus({ preventScroll: true });
  },

  init() {
    this.el.addEventListener('click', (e) => {
      e.stopPropagation();
      const btn = e.target.closest('[data-action]');
      if (!btn || btn.disabled) return;
      this.hide(true);
      this.items[Number(btn.dataset.action)]?.run();
    });
    this.el.addEventListener('keydown', (e) => {
      const buttons = [...this.el.querySelectorAll('.menu-item:not(:disabled)')];
      const i = buttons.indexOf(document.activeElement);
      if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        e.preventDefault();
        if (!buttons.length) return;
        const next = e.key === 'ArrowDown' ? (i + 1) % buttons.length : (i - 1 + buttons.length) % buttons.length;
        buttons[next].focus();
      } else if (e.key === 'Home' || e.key === 'End') {
        e.preventDefault();
        buttons[e.key === 'Home' ? 0 : buttons.length - 1]?.focus();
      } else if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        this.hide(true);
      } else if (e.key === 'Tab') {
        this.hide(false);
      }
    });
    document.addEventListener('click', () => this.hide(false));
    window.addEventListener('blur', () => this.hide(false));
    window.addEventListener('resize', () => this.hide(false));
  },
};

// ══════════════════════════════════════════════════════════════════════
// OPERATION REQUESTS & TOAST
// ══════════════════════════════════════════════════════════════════════
// Request timeouts in seconds; stop uses the server's default.
const OP_TIMEOUT = { start: 120, restart: 120, converge: 120, reprobe: 60 };

const API = {
  // Run an operation on a service or target, or with no kind on all ('reprobe all').
  async run(op, kind, name) {
    const label = `${op} ${name}`;
    const path = kind ? `/api/${op}/${kind}/${encodeURIComponent(name)}` : `/api/${op}/${name}`;
    const query = OP_TIMEOUT[op] ? `?timeout=${OP_TIMEOUT[op]}` : '';
    Op.requested(label);
    const { status, body, error } = await request(path + query, { method: 'POST' });

    if (status === 409) {
      // Another operation holds the server. Say what to do; the indicator
      // follows the event stream, which reports when that operation ends.
      const other = /operation in progress: (.+)$/.exec(error)?.[1] || 'another operation';
      Op.answered(label, null);
      Op.flash();
      Toast.show(`Not started: ${label}. Gantry is busy with ${other}; try again when it finishes.`, 'fail');
      return;
    }
    const res = error ? { ...body, result: body?.result || 'error', error } : body;
    Op.answered(label, res);
    if (res.result === 'ok') {
      Toast.show(`${label}: ok${res.duration_ms ? ` in ${fmtMs(res.duration_ms)}` : ''}`, 'ok');
    } else {
      const ng = res.not_green?.length ? ` Not ready: ${res.not_green.join(', ')}.` : '';
      Toast.show(`${label} ${res.result || 'failed'}: ${res.error || 'see the event list'}.${ng}`, 'fail');
    }
    Inspector.schedule();
  },
};

const Toast = {
  timer: null,
  show(msg, type) {
    const el = $('toast');
    el.textContent = msg;
    el.className = `toast-${type}`;
    el.setAttribute('role', type === 'fail' ? 'alert' : 'status');
    el.hidden = false;
    el.style.opacity = '1';
    clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      el.style.opacity = '0';
      this.timer = setTimeout(() => { el.hidden = true; }, 300);
    }, type === 'fail' ? 7000 : 3500);
  },
};

// ══════════════════════════════════════════════════════════════════════
// WEBSOCKET
// ══════════════════════════════════════════════════════════════════════
const WS = {
  retryDelay: 1000,

  status(cls, text) {
    const el = $('ws-status');
    el.className = cls;
    el.querySelector('.mark').dataset.st = cls === 'connected' ? 'green' : cls === 'disconnected' ? 'red' : 'pending';
    $('ws-text').textContent = text;
  },

  connect() {
    const ws = new WebSocket(`${location.protocol === 'https:' ? 'wss:' : 'ws:'}//${location.host}/api/ws`);
    ws.onopen = () => {
      this.retryDelay = 1000;
      this.status('connected', 'connected');
    };
    ws.onmessage = (e) => {
      let msg;
      try {
        msg = JSON.parse(e.data);
      } catch (err) {
        console.error('WS parse error:', err);
        return;
      }
      if (msg.type === 'snapshot') onSnapshot(msg);
      else onEvent(msg);
    };
    ws.onclose = () => {
      this.status('disconnected', `reconnecting in ${Math.round(this.retryDelay / 1000)}s`);
      setTimeout(() => this.connect(), this.retryDelay);
      this.retryDelay = Math.min(this.retryDelay * 2, 30000);
    };
  },
};

// The first message, and the next one after this client falls behind, is a
// snapshot: it replaces the state, the event history and the running operation.
function onSnapshot(msg) {
  applySnapshot(msg);
  Events.replace(msg.events || []);
  Op.fromSnapshot(msg.current_op, msg.current_op_since);
  updateView();
  Inspector.schedule();
}

// Every other message is one event, continuing where the history ends.
function onEvent(ev) {
  applyEvent(ev);
  if (ev.category === 'op') Op.onEvent(ev);
  updateView();
  Events.append(ev);
  if (Inspector.relevant(ev)) Inspector.schedule();
}

// ══════════════════════════════════════════════════════════════════════
// PANEL WIRING AND KEYBOARD
// ══════════════════════════════════════════════════════════════════════
function initPanels() {
  const toggle = (side) => {
    const collapsed = $('app').classList.toggle(`${side}-collapsed`);
    $(`${side}-collapse`).setAttribute('aria-expanded', String(!collapsed));
  };
  for (const side of ['left', 'right']) {
    $(`${side}-collapse`).addEventListener('click', () => toggle(side));
    $(`${side}-close`).addEventListener('click', () => toggle(side));
  }

  document.addEventListener('keydown', (e) => {
    if (ContextMenu.isOpen()) {
      if (e.key === 'Escape') ContextMenu.hide(true);
      return;
    }
    const t = e.target;
    if (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.isContentEditable) {
      if (e.key === 'Escape') t.blur();
      return;
    }
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    if (e.key === 'Escape') Interaction.clearSelection();
    else if (e.key === 'f' || e.key === 'F') Zoom.fit();
    else if (e.key === '+' || e.key === '=') Zoom.by(ZOOM_STEP);
    else if (e.key === '-' || e.key === '_') Zoom.by(1 / ZOOM_STEP);
    else return;
    e.preventDefault();
  });
}

// ══════════════════════════════════════════════════════════════════════
// INIT
// ══════════════════════════════════════════════════════════════════════
function loadELK() {
  return new Promise((resolve, reject) => {
    const s = document.createElement('script');
    s.src = '/ui/elk.bundled.js';
    s.onload = resolve;
    s.onerror = () => reject(new Error('failed to load the ELK.js layout engine'));
    document.head.appendChild(s);
  });
}

async function init() {
  initPanels();
  Zoom.init();
  Tree.init();
  Events.init();
  ContextMenu.init();
  Inspector.init();
  Op.render();
  WS.connect();

  try {
    await loadELK();
    const { body: graph, error } = await request('/api/graph');
    if (error) throw new Error(`GET /api/graph: ${error}`);
    S.graph = graph;
    initState(graph);

    S.layout = await Layout.compute(graph);
    Interaction.buildIndex(graph);
    $('loading').hidden = true;
    Graph.render(graph, S.layout);
    Tree.render();
  } catch (e) {
    $('loading').hidden = false;
    $('loading').innerHTML = `<span class="error">Could not load the graph: ${escHtml(String(e.message || e))}. Reload the page to retry.</span>`;
  }
}

init();
