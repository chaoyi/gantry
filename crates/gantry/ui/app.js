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
  events: [],
  selection: null,   // { type: 'probe'|'service'|'target', id }
  layout: null,      // positions from ELK
  transform: { x: 0, y: 0, scale: 1 },
  userMoved: false,  // the user panned or zoomed since the last fit
  autoScroll: true,
  wsRetryDelay: 1000,
};

// ══════════════════════════════════════════════════════════════════════
// CONSTANTS
// ══════════════════════════════════════════════════════════════════════
const CARD_W = 200, TARGET_W = 200;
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
function splitRef(ref) {
  const i = ref.indexOf('.');
  return i < 0 ? [ref, ''] : [ref.slice(0, i), ref.slice(i + 1)];
}
function refLabel(ref) { const [s, p] = splitRef(ref); return p === 'ready' ? s : ref; }
function fmtMs(ms) {
  if (ms === null || ms === undefined) return '';
  return ms < 1000 ? `${ms}ms` : `${(ms / 1000).toFixed(1)}s`;
}
function visibleProbes(svc) { return svc.probes.filter(c => c.name !== 'ready'); }
function svcCardH(svc) { return HEADER_H + visibleProbes(svc).length * PROBE_H + CARD_PAD * 2; }
function rowY(i) { return HEADER_H + CARD_PAD + i * PROBE_H; }
function svcByName(name) { return S.graph?.services.find(s => s.name === name); }
function tgtByName(name) { return S.graph?.targets.find(t => t.name === name); }

// Configured probes of a target. Older servers send only the transitive list.
function directProbesOf(tgt, tgtMap) {
  if (Array.isArray(tgt.direct_probes)) return tgt.direct_probes;
  const inherited = new Set();
  for (const dep of (tgt.depends_on || [])) for (const p of (tgtMap[dep]?.probes || [])) inherited.add(p);
  return tgt.probes.filter(p => !inherited.has(p));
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
// STATE VOCABULARY — colours, marks, words
// ══════════════════════════════════════════════════════════════════════
const STATE_COLOR = { green: '#1fbf5f', red: '#ff6b6b', probing: '#88c0d0', pending: '#6b7790', stopped: '#4c566a' };
const STATE_WORD = { green: 'green', red: 'red', probing: 'checking', pending: 'pending', stopped: 'stopped', inactive: 'inactive' };

function markKind(st) {
  return (st === 'green' || st === 'red' || st === 'probing' || st === 'pending') ? st : 'stopped';
}
function stateColor(st) { return STATE_COLOR[markKind(st)]; }
function stateBgFill(st) {
  if (st === 'green') return '#1f3330';
  if (st === 'red') return '#43232b';
  if (st === 'stopped' || st === 'inactive') return '#272b33';
  return '#2e3440';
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
function svcReason(name) {
  const s = S.services[name];
  if (!s || s.state !== 'red') return null;
  if (s.reason) return s.reason;
  if (s.reason === null) return null;
  // Older servers omit service reasons from the WS snapshot; derive the same words.
  if (s.runtime === 'stopped' || s.runtime === 'crashed') return s.runtime;
  const svc = svcByName(name);
  const readiness = (svc?.probes || []).filter(p => p.readiness !== false && p.name !== 'ready').map(p => s.probes[p.name] || {});
  const red = readiness.find(p => p.state === 'red');
  if (red?.reason?.startsWith('dep red: ')) return `waiting for ${splitRef(red.reason.slice(9))[0]}`;
  if (red) return 'probe failed';
  if (readiness.some(p => p.state === 'pending' || p.state === 'probing')) return 'probes pending';
  return null;
}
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
  const i = ref.indexOf(':');
  const kind = ref.slice(0, i), id = ref.slice(i + 1);
  if (kind === 'svc') return svcMarkState(id);
  if (kind === 'tgt') return targetState(id);
  const [s, p] = splitRef(id);
  return effProbeState(s, p);
}
// Short text shown beside a tree row; empty when the row is healthy.
function refNote(ref) {
  const i = ref.indexOf(':');
  const kind = ref.slice(0, i), id = ref.slice(i + 1);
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

// Initialize from /api/graph. Won't overwrite data already set by the WS snapshot.
function initState(graph) {
  for (const svc of graph.services) {
    let cur = S.services[svc.name];
    if (!cur) {
      cur = S.services[svc.name] = {
        state: svc.state, runtime: svc.runtime, runtime_detail: svc.runtime_detail ?? null,
        reason: svc.reason ?? null, probes: {},
      };
    } else if (cur.reason === undefined && cur.state === svc.state) {
      cur.reason = svc.reason ?? null;
    }
    for (const probe of svc.probes) {
      if (!cur.probes[probe.name]) cur.probes[probe.name] = { state: probe.state, reason: probe.reason ?? null };
    }
  }
  for (const tgt of graph.targets) {
    if (!S.targets[tgt.name]) S.targets[tgt.name] = { state: tgt.state, reason: tgt.reason ?? null };
  }
}

// Bulk state from the WS snapshot.
function applySnapshot(msg) {
  for (const [name, d] of Object.entries(msg.services || {})) {
    const probes = {};
    for (const [pn, pd] of Object.entries(d.probes || {})) probes[pn] = { state: pd.state, reason: pd.reason ?? null };
    S.services[name] = {
      state: d.state, runtime: d.runtime, runtime_detail: d.runtime_detail ?? null,
      reason: 'reason' in d ? d.reason : undefined, probes,
    };
  }
  for (const [name, d] of Object.entries(msg.targets || {})) {
    S.targets[name] = { state: d.state, reason: d.reason ?? null };
  }
}

function targetEventReason(ev) {
  return ev.data?.state === 'red' ? (ev.data.reason ?? null) : null;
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
    if (d.target) S.targets[d.target] = { state: d.state, reason: targetEventReason(ev) };
  }
}

// ══════════════════════════════════════════════════════════════════════
// VIEW UPDATE — syncs SVG, tree and inspector marks to state
// ══════════════════════════════════════════════════════════════════════
function updateView() {
  if (!S.graph) return;
  if (Graph.idx) updateGraph();
  syncDomMarks($('left-panel'));
  syncDomMarks($('inspector'));
  $('insp-mark').dataset.st = S.selection ? markKind(refState(selectionRef(S.selection))) : 'stopped';
}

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

function updateGraph() {
  const G = Graph;
  const setStatus = (key, text, st, tip) => {
    G.each('status', key, el => { el.dataset.st = st; fitText(el, text, Number(el.dataset.maxw)); });
    G.each('tip', key, el => { if (el.textContent !== tip) el.textContent = tip; });
  };

  for (const svc of S.graph.services) {
    const st = svcState(svc.name);
    const off = st === 'stopped';
    const rec = S.services[svc.name] || {};
    G.each('bg', svc.name, el => el.style.fill = stateBgFill(st));
    G.each('mark', `svc:${svc.name}`, el => setSvgMark(el, svcMarkState(svc.name)));
    const status = svcStatusText(svc.name);
    const tip = [`${svc.name}: ${status}`, rec.runtime && rec.runtime !== 'running' ? `container ${rec.runtime}` : '', rec.runtime_detail || '']
      .filter(Boolean).join('\n');
    setStatus(`svc:${svc.name}`, status, svcMarkState(svc.name), tip);

    for (const probe of visibleProbes(svc)) {
      const ref = `${svc.name}.${probe.name}`;
      const ps = off ? 'stopped' : probeState(svc.name, probe.name);
      G.each('mark', `probe:${ref}`, el => setSvgMark(el, ps));
      const reason = probeReason(svc.name, probe.name);
      const tip = `${ref}: ${STATE_WORD[ps] || ps}${reason ? ` (${reason})` : ''}${probe.readiness === false ? `\n${TARGET_PROBE_HINT}` : ''}`;
      G.each('tip', `probe:${ref}`, el => { if (el.textContent !== tip) el.textContent = tip; });
      for (const dep of (probe.depends_on || [])) {
        const [ds, dp] = splitRef(dep);
        const dst = off ? 'stopped' : depState(effProbeState(ds, dp));
        G.each('mark', `dep:${ref}:${dep}`, el => setSvgMark(el, dst));
      }
    }
  }

  for (const tgt of S.graph.targets) {
    const ts = targetState(tgt.name);
    const off = ts === 'inactive' || ts === 'stopped';
    G.each('bg', `tgt:${tgt.name}`, el => el.style.fill = stateBgFill(ts));
    G.each('mark', `tgt:${tgt.name}`, el => setSvgMark(el, ts));
    const status = targetStatusText(tgt.name);
    setStatus(`tgt:${tgt.name}`, status, ts, `${tgt.name}: ${status}`);
    for (const dep of (tgt.depends_on || [])) {
      G.each('mark', `tgt-dep:${tgt.name}:${dep}`, el => setSvgMark(el, off ? 'stopped' : depState(targetState(dep))));
    }
    for (const ref of tgt._direct) {
      const [s, p] = splitRef(ref);
      G.each('mark', `tgt-probe:${tgt.name}:${ref}`, el => setSvgMark(el, off ? 'stopped' : depState(effProbeState(s, p))));
    }
  }

  // Edge colours: stroke by source state, animate active flows.
  G.root.querySelectorAll('path[data-from]').forEach(edge => {
    const from = edge.dataset.from, to = edge.dataset.to;
    let srcSt;
    if (from.startsWith('target:')) srcSt = targetState(from.slice(7));
    else { const [s, c] = splitRef(from); srcSt = (s && c) ? probeState(s, c) : 'stopped'; }

    let destSt = null;
    if (to) {
      if (to.startsWith('target:')) destSt = targetState(to.slice(7));
      else if (to.includes('.')) { const [ds, dc] = splitRef(to); destSt = probeState(ds, dc); }
      else destSt = svcState(to);
    }
    const isOff = (st) => st === 'stopped' || st === 'inactive';
    const eff = (!(isOff(srcSt) && isOff(destSt)) && srcSt === 'stopped' && destSt && !isOff(destSt)) ? 'red' : srcSt;
    edge.style.stroke = stateColor(eff);
    edge.classList.remove('edge-pulse', 'edge-flow');
    if (eff === 'green' && destSt && destSt !== 'green') edge.classList.add('edge-flow');
    else if (eff === 'probing' || eff === 'pending') edge.classList.add('edge-pulse');
  });
}

// ══════════════════════════════════════════════════════════════════════
// LAYOUT (ELK.js powered)
// ══════════════════════════════════════════════════════════════════════
const Layout = {
  async compute(graph) {
    const svcs = graph.services;
    const tgts = graph.targets;
    const svcMap = {};
    for (const s of svcs) svcMap[s.name] = s;
    const tgtMap = {};
    for (const t of tgts) tgtMap[t.name] = t;

    // Port of a probe reference: its row, or the header for `ready` and unknown probes.
    const portOf = (ref, side) => {
      const [s, p] = splitRef(ref);
      const svc = svcMap[s];
      if (!svc) return null;
      return visibleProbes(svc).some(c => c.name === p) ? `${ref}.${side}` : `${s}.header.${side}`;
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
      positions[node.id] = { x: node.x, y: node.y, w: node.width, h: node.height, type: 'service' };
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

    const tgtH = (t) => HEADER_H + ((t.depends_on || []).length + t._direct.length) * PROBE_H + CARD_PAD * 2;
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
      positions[`target:${t.name}`] = { x: maxX + 100, y, w: TARGET_W, h, type: 'target' };
      y += h + NODE_GAP;
    }
    return positions;
  },

  probeAnchor(positions, svcName, probeIdx, side) {
    const p = positions[svcName];
    if (!p) return { x: 0, y: 0 };
    return { x: side === 'left' ? p.x : p.x + p.w, y: p.y + rowY(probeIdx) + PROBE_H / 2 };
  },
  headerAnchor(positions, key, side) {
    const p = positions[key];
    if (!p) return { x: 0, y: 0 };
    return { x: side === 'left' ? p.x : p.x + p.w, y: p.y + ANCHOR_Y };
  },
};

// ══════════════════════════════════════════════════════════════════════
// GRAPH RENDERER
// ══════════════════════════════════════════════════════════════════════
const Graph = {
  root: null,
  edgeGroup: null,
  nodeGroup: null,
  fgGroup: null,
  elements: {},
  idx: null,   // kind → Map(key → [elements]) for marks, backgrounds, status lines, tooltips

  reg(kind, key, el) {
    const m = this.idx[kind];
    if (!m.has(key)) m.set(key, []);
    m.get(key).push(el);
    return el;
  },
  each(kind, key, fn) { const l = this.idx[kind].get(key); if (l) l.forEach(fn); },

  render(graph, positions) {
    this.root = $('graph-root');
    this.root.replaceChildren();
    this.elements = {};
    this.idx = { mark: new Map(), bg: new Map(), status: new Map(), tip: new Map() };
    this.edgeGroup = svgEl('g', { id: 'edges' });
    this.nodeGroup = svgEl('g', { id: 'nodes' });
    this.fgGroup = svgEl('g', { id: 'fg' });
    this.root.append(this.edgeGroup, this.nodeGroup, this.fgGroup);

    const svcMap = {};
    for (const s of graph.services) svcMap[s.name] = s;
    const probeAnchorFor = (svcName, probeName, side) => {
      const svc = svcMap[svcName];
      const idx = svc ? visibleProbes(svc).findIndex(c => c.name === probeName) : -1;
      if (idx < 0) return Layout.headerAnchor(positions, svcName, side);
      return Layout.probeAnchor(positions, svcName, idx, side);
    };
    const edge = (from, to, cls, data) => {
      this.edgeGroup.appendChild(svgEl('path', { d: bezier(from.x, from.y, to.x, to.y), class: cls,
        'data-from': data.from, 'data-to': data.to, 'data-type': data.type }));
    };

    // Inter-service edges
    for (const svc of graph.services) {
      for (const ref of svc.start_after) {
        const [depSvc, depProbe] = splitRef(ref);
        if (!svcMap[depSvc]) continue;
        edge(probeAnchorFor(depSvc, depProbe, 'right'), Layout.headerAnchor(positions, svc.name, 'left'),
          'edge-start-after', { from: ref, to: svc.name, type: 'start_after' });
      }
      visibleProbes(svc).forEach((probe, ci) => {
        for (const ref of (probe.depends_on || [])) {
          const [depSvc, depProbe] = splitRef(ref);
          if (!depProbe || depSvc === svc.name || !svcMap[depSvc]) continue;
          edge(probeAnchorFor(depSvc, depProbe, 'right'), Layout.probeAnchor(positions, svc.name, ci, 'left'),
            'edge-depends-on', { from: ref, to: `${svc.name}.${probe.name}`, type: 'depends_on' });
        }
      });
    }

    // Target edges: configured probes and dependency targets only. Targets
    // share one column, so a dependency between them is a bracket on the left.
    for (const tgt of graph.targets) {
      const deps = tgt.depends_on || [];
      const tp = positions[`target:${tgt.name}`];
      const rowAnchor = (i) => ({ x: tp.x, y: tp.y + rowY(i) + PROBE_H / 2 });
      deps.forEach((depName, di) => {
        const from = Layout.headerAnchor(positions, `target:${depName}`, 'left'), to = rowAnchor(di);
        this.edgeGroup.appendChild(svgEl('path', { d: bracket(from.x, from.y, to.y), class: 'edge-target-dep',
          'data-from': `target:${depName}`, 'data-to': `target:${tgt.name}`, 'data-type': 'target-dep' }));
      });
      tgt._direct.forEach((ref, ti) => {
        const [depSvc, depProbe] = splitRef(ref);
        if (!svcMap[depSvc]) return;
        edge(probeAnchorFor(depSvc, depProbe, 'right'), rowAnchor(deps.length + ti),
          'edge-target', { from: ref, to: `target:${tgt.name}`, type: 'target' });
      });
    }

    for (const svc of graph.services) this.renderService(svc, positions[svc.name]);
    for (const tgt of graph.targets) this.renderTarget(tgt, positions[`target:${tgt.name}`]);

    updateView();
    Zoom.fit();
  },

  // Card frame and two-line header (name, then state or reason).
  card(cls, data, p, rx, key, bgKey, name, label, onSelect, onMenu) {
    const g = svgEl('g', { class: cls, ...data, transform: `translate(${p.x},${p.y})`, tabindex: 0, role: 'button', 'aria-label': label });
    this.nodeGroup.appendChild(g);   // attached first so text can be measured
    g.addEventListener('contextmenu', (e) => { e.preventDefault(); onMenu(e, g); });
    g.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); onSelect(); }
    });
    g.appendChild(this.reg('bg', bgKey, svgEl('rect', { class: 'card-bg', width: p.w, height: p.h, rx, ry: rx,
      fill: 'var(--card-bg)', stroke: 'var(--card-border)', 'stroke-width': 1, 'data-bg': bgKey })));
    g.appendChild(svgEl('path', { d: `M0,${HEADER_H} V${rx} Q0,0 ${rx},0 H${p.w - rx} Q${p.w},0 ${p.w},${rx} V${HEADER_H} Z`, fill: '#1e222a40' }));
    g.appendChild(this.reg('mark', key, newSvgMark(14, ANCHOR_Y, 4.5)));
    const title = svgEl('text', { x: 26, y: NAME_Y, class: 'svc-header-text' });
    g.appendChild(title);
    fitText(title, name, p.w - 34);
    g.appendChild(this.reg('status', key, svgEl('text', { x: 26, y: STATUS_Y, class: 'card-status', 'data-maxw': p.w - 34 })));
    const hit = svgEl('rect', { width: p.w, height: HEADER_H, class: 'header-hit' });
    hit.appendChild(this.reg('tip', key, svgEl('title')));
    hit.addEventListener('click', onSelect);
    g.appendChild(hit);
    return g;
  },

  rowHit(g, w, cy, tipKey, onClick, attrs) {
    const hit = svgEl('rect', { x: 0, y: cy, width: w, height: PROBE_H, class: 'probe-hit', ...(attrs || {}) });
    const tip = svgEl('title');
    hit.appendChild(tipKey ? this.reg('tip', tipKey, tip) : tip);
    hit.addEventListener('click', (e) => { e.stopPropagation(); onClick(); });
    g.appendChild(hit);
    return tip;
  },

  renderService(svc, p) {
    const g = this.card('svc-card', { 'data-svc': svc.name }, p, 6, `svc:${svc.name}`, svc.name, svc.name,
      `Service ${svc.name}`, () => Interaction.selectService(svc.name), (e, el) => ContextMenu.showService(e, svc.name, el));

    const visProbes = visibleProbes(svc);
    visProbes.forEach((probe, ci) => {
      const cy = rowY(ci), mid = cy + PROBE_H / 2, ref = `${svc.name}.${probe.name}`;
      g.appendChild(this.reg('mark', `probe:${ref}`, newSvgMark(14, mid, 3.5)));
      const label = svgEl('text', { x: 26, y: mid + 4, class: probe.readiness === false ? 'probe-text event-only' : 'probe-text' });
      label.textContent = probe.name;
      g.appendChild(label);

      // Cross-service dependency marks, labelled when they fit.
      const crossDeps = (probe.depends_on || []).filter(d => splitRef(d)[0] !== svc.name);
      if (crossDeps.length) {
        const labels = crossDeps.map(refLabel);
        const available = p.w - 8 - (26 + probe.name.length * CHAR_W + 10);
        const showLabels = labels.reduce((s, l) => s + l.length * CHAR_W + 14, 0) < available;
        let dx = p.w - 8;
        for (let di = crossDeps.length - 1; di >= 0; di--) {
          if (showLabels) {
            const t = svgEl('text', { x: dx, y: mid + 4, class: 'probe-dep-label', 'text-anchor': 'end' });
            t.textContent = labels[di];
            g.appendChild(t);
            dx -= labels[di].length * CHAR_W + 8;
          }
          g.appendChild(this.reg('mark', `dep:${ref}:${crossDeps[di]}`, newSvgMark(dx, mid, 2.8)));
          dx -= 10;
        }
      }
      this.rowHit(g, p.w, cy, `probe:${ref}`, () => Interaction.selectProbe(ref), { 'data-probe-hit': ref });
    });

    // Intra-service dependency arcs: a bracket on the card's left edge.
    const visIdx = {};
    visProbes.forEach((c, i) => { visIdx[c.name] = i; });
    visProbes.forEach((probe, ci) => {
      for (const ref of (probe.depends_on || [])) {
        const [depSvc, depProbe] = splitRef(ref);
        const di = visIdx[depProbe];
        if (depSvc !== svc.name || di === undefined) continue;
        this.edgeGroup.appendChild(svgEl('path', {
          d: bracket(p.x, p.y + rowY(di) + PROBE_H / 2, p.y + rowY(ci) + PROBE_H / 2),
          class: 'intra-arc', 'data-from': ref, 'data-to': `${svc.name}.${probe.name}`, 'data-type': 'intra',
        }));
      }
    });
    this.elements[`svc:${svc.name}`] = g;
  },

  renderTarget(tgt, p) {
    const g = this.card('target-card', { 'data-target': tgt.name }, p, 10, `tgt:${tgt.name}`, `tgt:${tgt.name}`, tgt.name,
      `Target ${tgt.name}`, () => Interaction.selectTarget(tgt.name), (e, el) => ContextMenu.showTarget(e, tgt.name, el));
    let row = 0;
    for (const depName of (tgt.depends_on || [])) {
      const cy = rowY(row++), mid = cy + PROBE_H / 2;
      g.appendChild(this.reg('mark', `tgt-dep:${tgt.name}:${depName}`, newSvgMark(14, mid, 3.5)));
      g.appendChild(svgEl('rect', { x: 24, y: mid - 7, width: 28, height: 14, rx: 2, fill: 'var(--card-border)' }));
      g.appendChild(svgEl('text', { x: 38, y: mid + 4, class: 'target-badge', 'text-anchor': 'middle' })).textContent = 'TGT';
      const t = svgEl('text', { x: 58, y: mid + 4, class: 'probe-text' });
      g.appendChild(t);
      fitText(t, depName, p.w - 64);
      this.rowHit(g, p.w, cy, null, () => Interaction.selectTarget(depName)).textContent = `target ${depName}`;
    }
    for (const ref of tgt._direct) {
      const cy = rowY(row++), mid = cy + PROBE_H / 2;
      const [s, pr] = splitRef(ref);
      g.appendChild(this.reg('mark', `tgt-probe:${tgt.name}:${ref}`, newSvgMark(14, mid, 3.5)));
      const t = svgEl('text', { x: 26, y: mid + 4, class: 'probe-text' });
      g.appendChild(t);
      fitText(t, refLabel(ref), p.w - 34);
      const select = pr === 'ready' ? () => Interaction.selectService(s) : () => Interaction.selectProbe(ref);
      this.rowHit(g, p.w, cy, null, select).textContent = ref;
    }
    this.elements[`tgt:${tgt.name}`] = g;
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
      if (e.target.closest('.svc-card, .target-card')) return;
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
  expanded: new Set(),

  row({ key, cls, data, chevron, label, ref, badge, title }) {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = `tree-node${cls ? ` ${cls}` : ''}`;
    b.dataset.key = key;
    Object.assign(b.dataset, data);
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
      const open = this.expanded.has(svc.name);
      const node = this.row({ key: `svc:${svc.name}`, data: { svc: svc.name }, chevron: open, label: svc.name, ref: `svc:${svc.name}` });
      node.addEventListener('click', () => {
        if (this.expanded.has(svc.name)) this.expanded.delete(svc.name);
        else this.expanded.add(svc.name);
        this.render();
        Interaction.selectService(svc.name);
      });
      node.addEventListener('contextmenu', (e) => { e.preventDefault(); ContextMenu.showService(e, svc.name, node); });
      st.appendChild(node);

      const list = document.createElement('div');
      list.className = `tree-probes${open ? '' : ' collapsed'}`;
      for (const probe of visibleProbes(svc)) {
        const ref = `${svc.name}.${probe.name}`;
        const cn = this.row({ key: `probe:${ref}`, cls: 'probe-node', data: { probe: ref }, label: probe.name, ref: `probe:${ref}`,
          title: probe.readiness === false ? TARGET_PROBE_HINT : '' });
        cn.addEventListener('click', (e) => { e.stopPropagation(); Interaction.selectProbe(ref); });
        cn.addEventListener('contextmenu', (e) => { e.preventDefault(); ContextMenu.showService(e, svc.name, cn); });
        list.appendChild(cn);
      }
      st.appendChild(list);
    }

    for (const tgt of S.graph.targets) {
      const tgtKey = `tgt:${tgt.name}`;
      const open = this.expanded.has(tgtKey);
      const hasChildren = tgt._direct.length > 0 || (tgt.depends_on || []).length > 0;
      const node = this.row({ key: tgtKey, cls: 'target-node', data: { target: tgt.name }, chevron: hasChildren ? open : null,
        label: tgt.name, ref: tgtKey });
      node.addEventListener('click', () => {
        if (hasChildren) {
          if (this.expanded.has(tgtKey)) this.expanded.delete(tgtKey);
          else this.expanded.add(tgtKey);
          this.render();
        }
        Interaction.selectTarget(tgt.name);
      });
      node.addEventListener('contextmenu', (e) => { e.preventDefault(); ContextMenu.showTarget(e, tgt.name, node); });
      tt.appendChild(node);

      if (!hasChildren) continue;
      const children = document.createElement('div');
      children.className = `tree-probes${open ? '' : ' collapsed'}`;
      for (const dep of (tgt.depends_on || [])) {
        const dn = this.row({ key: `${tgtKey}>tgt:${dep}`, cls: 'probe-node target-node', data: { target: dep }, label: dep,
          ref: `tgt:${dep}`, badge: 'TGT' });
        dn.addEventListener('click', (e) => { e.stopPropagation(); Interaction.selectTarget(dep); });
        children.appendChild(dn);
      }
      for (const ref of tgt._direct) {
        const [s, p] = splitRef(ref);
        const cn = this.row({ key: `${tgtKey}>probe:${ref}`, cls: 'probe-node', data: { probe: ref }, label: refLabel(ref), ref: p === 'ready' ? `svc:${s}` : `probe:${ref}` });
        cn.addEventListener('click', (e) => {
          e.stopPropagation();
          if (p === 'ready') Interaction.selectService(s); else Interaction.selectProbe(ref);
        });
        children.appendChild(cn);
      }
      tt.appendChild(children);
    }

    if (focusKey) document.querySelector(`#left-panel [data-key="${CSS.escape(focusKey)}"]`)?.focus();
    updateView();
  },

  syncSelection(sel, probeSet) {
    document.querySelectorAll('#left-panel .tree-node.selected').forEach(n => n.classList.remove('selected'));
    if (!sel) return;

    if (probeSet) {
      const involved = new Set();
      for (const c of probeSet) involved.add(splitRef(c)[0]);
      for (const tgt of S.graph?.targets || []) {
        if (tgt.probes.some(c => probeSet.has(c))) involved.add(`tgt:${tgt.name}`);
      }
      this.expanded = involved;
      this.render();
    }

    let q;
    if (sel.type === 'service') q = `.tree-node[data-svc="${CSS.escape(sel.id)}"]`;
    else if (sel.type === 'probe') q = `.tree-node[data-probe="${CSS.escape(sel.id)}"]`;
    else if (sel.type === 'target') q = `.tree-node[data-target="${CSS.escape(sel.id)}"]`;
    const el = q && document.querySelector(q);
    if (el) {
      el.classList.add('selected');
      el.scrollIntoView({ block: 'nearest' });
    }
  },
};

// ══════════════════════════════════════════════════════════════════════
// EVENTS (RIGHT PANEL)
// ══════════════════════════════════════════════════════════════════════
const BADGE = { service: 'SVC', probe_state: 'PRB', probe: 'ATT', target: 'TGT', op: 'CMD', message: 'MSG' };

const Events = {
  append(ev) {
    S.events.push(ev);
    if (S.events.length > MAX_EVENTS) S.events.shift();
    const list = $('event-list');
    const row = this.createRow(ev, false);
    list.appendChild(row);
    while (list.children.length > MAX_EVENTS) list.removeChild(list.firstChild);
    this.applyFilter(row);
    if (S.autoScroll) list.scrollTop = list.scrollHeight;
    else if (row.style.display !== 'none') $('new-events-btn').hidden = false;
  },

  // Replace the list with the server's recent history (WS snapshot).
  replace(events) {
    const list = $('event-list');
    S.events = events.slice(-MAX_EVENTS);
    const frag = document.createDocumentFragment();
    for (const ev of S.events) frag.appendChild(this.createRow(ev, true));
    list.replaceChildren(frag);
    this.applyFilterAll();
    list.scrollTop = list.scrollHeight;
    S.autoScroll = true;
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

  createRow(ev, replayed) {
    const row = document.createElement('div');
    row.className = `event-row${replayed ? ' replayed' : ''}`;
    row.dataset.category = ev.category;
    row.dataset.level = ev.level || 'info';

    const ts = new Date(ev.ts).toLocaleTimeString('en-GB', { hour12: false, hour: '2-digit', minute: '2-digit', second: '2-digit' });
    const badge = BADGE[ev.category] || ev.category;
    row.dataset.searchtext = `${ts} ${badge} ${ev.category} ${ev.entity || ''} ${ev.summary || ''}`.toLowerCase();
    const hasDetail = ev.detail && ev.detail.length > 0;
    row.innerHTML = `<span class="ts">${ts}</span><span class="badge badge-${escHtml(ev.category)}">${escHtml(badge)}</span>`
      + `${this.indicator(ev)}<span class="summary">${escHtml(ev.summary)}</span>`
      + (hasDetail ? '<button type="button" class="expand-btn" aria-expanded="false" title="Show detail">+</button>' : '');

    row.addEventListener('click', () => {
      const entity = ev.entity;
      if (!entity) return;
      const isTarget = !!tgtByName(entity);
      if (entity.includes('.')) Interaction.selectProbe(entity);
      else if (isTarget) Interaction.selectTarget(entity);
      else if (svcByName(entity)) Interaction.selectService(entity);
      else return;
      // Flash the card
      const card = Graph.elements[isTarget ? `tgt:${entity}` : `svc:${splitRef(entity)[0]}`];
      const bg = card?.querySelector('[data-bg]');
      if (!bg) return;
      bg.style.transition = 'stroke 1.5s';
      bg.style.stroke = '#a0a8b8';
      setTimeout(() => {
        bg.style.stroke = '';
        setTimeout(() => { bg.style.transition = ''; Interaction.reapplySelectionStroke(); }, 1500);
      }, 100);
    });

    if (!hasDetail) return row;
    const detail = document.createElement('div');
    detail.className = 'event-detail';
    detail.textContent = ev.detail.join('\n');
    const btn = row.querySelector('.expand-btn');
    btn.addEventListener('click', (e) => {
      e.stopPropagation();
      const open = detail.classList.toggle('open');
      btn.textContent = open ? '−' : '+';
      btn.setAttribute('aria-expanded', String(open));
    });
    const wrapper = document.createElement('div');
    wrapper.append(row, detail);
    return wrapper;
  },

  applyFilter(el) {
    const verbose = $('event-verbose').checked;
    const search = $('event-search').value.toLowerCase();
    const items = el ? [el] : $('event-list').children;
    for (const item of items) {
      const row = item.classList.contains('event-row') ? item : item.querySelector('.event-row');
      if (!row) continue;
      const levelMatch = verbose || row.dataset.level !== 'debug';
      const searchMatch = !search || (row.dataset.searchtext || '').includes(search);
      item.style.display = levelMatch && searchMatch ? '' : 'none';
    }
  },

  applyFilterAll() { this.applyFilter(null); },
};

// ══════════════════════════════════════════════════════════════════════
// INTERACTION (selection and highlighting)
// ══════════════════════════════════════════════════════════════════════
function selectionRef(sel) {
  if (sel.type === 'service') return `svc:${sel.id}`;
  if (sel.type === 'target') return `tgt:${sel.id}`;
  return `probe:${sel.id}`;
}

const Interaction = {
  depForward: {},   // probe → [probes it depends_on]
  depReverse: {},   // probe → [probes that depend on it]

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

  walkUp(probeId, visited) {
    if (visited.has(probeId)) return;
    visited.add(probeId);
    for (const dep of (this.depForward[probeId] || [])) this.walkUp(dep, visited);
  },
  walkDown(probeId, visited) {
    if (visited.has(probeId)) return;
    visited.add(probeId);
    for (const dep of (this.depReverse[probeId] || [])) this.walkDown(dep, visited);
  },
  collectChain(seeds) {
    const up = new Set(), down = new Set();
    for (const s of seeds) this.walkUp(s, up);
    for (const s of seeds) this.walkDown(s, down);
    return new Set([...up, ...down]);
  },

  selectProbe(probeId) {
    if (!S.graph) return;
    S.selection = { type: 'probe', id: probeId };
    const chain = this.collectChain([probeId]);
    this.highlight(chain, new Set([probeId]));
    Tree.syncSelection(S.selection, chain);
    Inspector.show();
  },

  selectService(svcName) {
    const svc = svcByName(svcName);
    if (!svc) return;
    S.selection = { type: 'service', id: svcName };
    const ownProbes = new Set(svc.probes.map(c => `${svcName}.${c.name}`));
    const chain = this.collectChain([...ownProbes]);
    this.highlight(chain, ownProbes);
    Tree.syncSelection(S.selection, chain);
    Inspector.show();
  },

  selectTarget(tgtName) {
    const tgt = tgtByName(tgtName);
    if (!tgt) return;
    S.selection = { type: 'target', id: tgtName };
    const chain = new Set();
    for (const s of tgt.probes) this.walkUp(s, chain);
    this.highlight(chain, chain);
    Tree.syncSelection(S.selection, chain);
    Inspector.show();
  },

  clearSelection() {
    S.selection = null;
    if (Graph.root) {
      Object.values(Graph.elements).forEach(el => { el.style.opacity = ''; });
      Graph.root.querySelectorAll('[data-bg]').forEach(el => { el.style.stroke = ''; el.style.strokeWidth = ''; });
      Graph.fgGroup.querySelectorAll('path').forEach(el => Graph.edgeGroup.appendChild(el));
      Graph.edgeGroup.querySelectorAll('path').forEach(el => { el.style.opacity = ''; });
    }
    Tree.syncSelection(null);
    Inspector.hide();
  },

  reapplySelectionStroke() {
    if (!S.selection || !Graph.idx) return;
    const key = S.selection.type === 'target' ? `tgt:${S.selection.id}` : splitRef(S.selection.id)[0];
    Graph.each('bg', key, bg => { bg.style.stroke = 'var(--accent)'; bg.style.strokeWidth = '1.5'; });
  },

  highlight(probeSet, targetMatchProbes) {
    if (!Graph.root) return;
    const involvedSvcs = new Set();
    for (const c of probeSet) involvedSvcs.add(splitRef(c)[0]);
    const involvedTgts = new Set();
    for (const tgt of S.graph.targets) {
      if (tgt.probes.some(c => targetMatchProbes.has(c))) involvedTgts.add(tgt.name);
    }
    if (S.selection?.type === 'target') involvedTgts.add(S.selection.id);

    Graph.root.querySelectorAll('[data-bg]').forEach(el => { el.style.stroke = ''; el.style.strokeWidth = ''; });
    this.reapplySelectionStroke();

    for (const svc of S.graph.services) {
      const el = Graph.elements[`svc:${svc.name}`];
      if (el) el.style.opacity = involvedSvcs.has(svc.name) ? '1' : '0.15';
    }
    for (const tgt of S.graph.targets) {
      const el = Graph.elements[`tgt:${tgt.name}`];
      if (el) el.style.opacity = involvedTgts.has(tgt.name) ? '1' : '0.15';
    }

    Graph.root.querySelectorAll('path[data-type]').forEach(path => {
      const from = path.dataset.from, to = path.dataset.to, type = path.dataset.type;
      let show = false;
      if (type === 'start_after') show = probeSet.has(from) && involvedSvcs.has(to);
      else if (type === 'depends_on' || type === 'intra') show = probeSet.has(from) && probeSet.has(to);
      else if (type === 'target') show = probeSet.has(from) && involvedTgts.has(to.slice(7));
      else if (type === 'target-dep') show = involvedTgts.has(from.slice(7)) && involvedTgts.has(to.slice(7));
      path.style.opacity = show ? '0.9' : '0.06';
      if (show) Graph.fgGroup.appendChild(path);
      else Graph.edgeGroup.appendChild(path);
    });
  },
};

// ══════════════════════════════════════════════════════════════════════
// ACTIONS — shared by the context menu and the inspector
// ══════════════════════════════════════════════════════════════════════
const Actions = {
  service(name) {
    return [
      { id: 'start', label: 'Start', run: () => API.startService(name) },
      { id: 'stop', label: 'Stop', danger: true, run: () => API.stopService(name) },
      { id: 'restart', label: 'Restart', run: () => API.restartService(name) },
      { sep: true },
      { id: 'reprobe', label: 'Reprobe', run: () => API.reprobeService(name) },
    ];
  },
  target(name) {
    return [
      { id: 'converge', label: 'Converge', run: () => API.convergeTarget(name) },
      { id: 'reprobe', label: 'Reprobe', run: () => API.reprobeTarget(name) },
    ];
  },
  all() {
    const items = (S.graph?.targets || []).map(t => ({ id: `converge:${t.name}`, label: `Converge ${t.name}`, run: () => API.convergeTarget(t.name) }));
    if (items.length) items.push({ sep: true });
    items.push({ id: 'reprobe-all', label: 'Reprobe all', run: () => API.reprobeAll() });
    return items;
  },
};

// ══════════════════════════════════════════════════════════════════════
// INSPECTOR (top of the right panel)
// ══════════════════════════════════════════════════════════════════════
const Inspector = {
  detail: null,     // { key, data, error } for the current selection
  seq: 0,
  timer: null,
  actions: [],

  key() { return S.selection ? `${S.selection.type}:${S.selection.id}` : null; },

  show() {
    $('inspector').hidden = false;
    if (this.detail?.key !== this.key()) this.detail = null;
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
    const sel = S.selection;
    if (!sel) return false;
    if (ev.category === 'op') return ev.data?.result !== undefined && ev.data?.result !== null;
    const svc = splitRef(ev.entity || '')[0];
    if (sel.type === 'target') {
      const tgt = tgtByName(sel.id);
      if (ev.category === 'target') return ev.entity === sel.id || (tgt?.depends_on || []).includes(ev.entity);
      return (tgt?.probes || []).some(p => splitRef(p)[0] === svc);
    }
    return svc === splitRef(sel.id)[0];
  },

  async fetch() {
    const sel = S.selection;
    if (!sel) return;
    const key = this.key();
    const seq = ++this.seq;
    const url = sel.type === 'target'
      ? `/api/target/${encodeURIComponent(sel.id)}`
      : `/api/service/${encodeURIComponent(sel.type === 'probe' ? splitRef(sel.id)[0] : sel.id)}`;
    let data = null, error = null;
    try {
      const resp = await fetch(url);
      if (resp.ok) data = await resp.json();
      else {
        let body = null;
        try { body = await resp.json(); } catch { /* bare status */ }
        error = body?.error || (resp.status === 404 ? 'not found on the server' : `HTTP ${resp.status}`);
      }
    } catch {
      error = 'gantry is unreachable';
    }
    if (seq !== this.seq || key !== this.key()) return;
    this.detail = { key, data, error };
    this.render();
  },

  render() {
    const sel = S.selection;
    if (!sel) return;
    const body = $('insp-body');
    const focused = body.contains(document.activeElement) ? document.activeElement.dataset.fk : null;
    const d = this.detail?.key === this.key() ? this.detail : null;
    const kind = { service: 'service', probe: 'probe', target: 'target' }[sel.type];
    $('insp-title').textContent = sel.id;
    $('insp-kind').textContent = kind;

    let html;
    if (sel.type === 'service') html = this.serviceHtml(sel.id, d?.data);
    else if (sel.type === 'probe') html = this.probeHtml(sel.id, d?.data);
    else html = this.targetHtml(sel.id, d?.data);
    if (!d) html += '<p class="insp-note">Loading details…</p>';
    else if (d.error) html += `<p class="insp-note error">Could not load details: ${escHtml(d.error)}</p>`;
    body.innerHTML = html;
    Op.syncBusy();
    updateView();
    if (focused) body.querySelector(`[data-fk="${CSS.escape(focused)}"]`)?.focus();
  },

  stateHtml(st, reasons) {
    const list = (reasons || []).filter(Boolean);
    const word = `<span class="word">${escHtml(STATE_WORD[st] || st)}</span>`;
    let text = word;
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
    const i = ref.indexOf(':');
    return `<button type="button" class="chip" data-goto="${escHtml(ref)}" data-fk="goto:${escHtml(ref)}">${markHtml(refState(ref), ref)}${escHtml(label ?? ref.slice(i + 1))}</button>`;
  },
  probeChip(ref) {
    const [s, p] = splitRef(ref);
    return p === 'ready' ? this.chip(`svc:${s}`, ref) : this.chip(`probe:${ref}`);
  },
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
    return S.graph.targets.filter(t => t._direct.some(r => splitRef(r)[0] === svcName)).map(t => t.name);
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
    const targets = S.graph.targets.filter(t => t._direct.includes(ref)).map(t => t.name);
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
      ['Probes', this.chips((tgt?._direct || []).map(r => this.probeChip(r)))],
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
      if (!go) return;
      const ref = go.dataset.goto, i = ref.indexOf(':');
      const kind = ref.slice(0, i), id = ref.slice(i + 1);
      if (kind === 'svc') Interaction.selectService(id);
      else if (kind === 'tgt') Interaction.selectTarget(id);
      else Interaction.selectProbe(id);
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
const Op = {
  current: null,   // { label, since, local } — local: started by this page
  last: null,      // { label, result, ms }
  server: null,    // { label, since } — the server's operation, per the event stream
  tickTimer: null,

  set(label, local, since) {
    this.current = { label, since: since ?? Date.now(), local };
    this.render();
    this.syncBusy();
    clearInterval(this.tickTimer);
    this.tickTimer = setInterval(() => this.renderTime(), 1000);
  },

  finish(label, result, ms) {
    this.current = null;
    clearInterval(this.tickTimer);
    this.last = { label, result, ms };
    this.render();
    this.syncBusy();
  },

  // From a snapshot: the operation running at the end of its events. Every
  // operation reports its completion as a later op event; a lagging or
  // reconnecting client receives a fresh snapshot instead.
  fromServer(currentOp, since) {
    this.server = currentOp ? { label: currentOp, since: since ?? Date.now() } : null;
    if (this.current?.local) return;
    if (currentOp) {
      if (this.current?.label !== currentOp) this.set(currentOp, false, since);
    } else if (this.current) {
      this.finish(this.current.label, null, null);
    }
  },

  onEvent(ev) {
    const d = ev.data || {};
    const label = [d.op, d.scope].filter(Boolean).join(' ');
    const running = d.result === undefined || d.result === null;
    this.server = running ? { label, since: ev.ts ?? Date.now() } : null;
    if (this.current?.local) return;   // this page reports its own request
    if (running) this.set(label, false, ev.ts);
    else this.finish(label, d.result, d.duration_ms);
  },

  // The server refused this page's request: drop its optimistic state and
  // show what the event stream says is running, which may already be nothing.
  refused(label) {
    if (!(this.current?.local && this.current.label === label)) return;
    this.current = null;
    if (this.server) {
      this.set(this.server.label, false, this.server.since);
    } else {
      clearInterval(this.tickTimer);
      this.render();
      this.syncBusy();
    }
  },

  render() {
    const el = $('op-status');
    const text = $('op-text'), icon = el.querySelector('.op-icon');
    if (this.current) {
      el.className = 'running';
      icon.textContent = '';
      text.textContent = `Running ${this.current.label}`;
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
    this.renderTime();
  },

  renderTime() {
    const t = $('op-time');
    t.textContent = this.current ? `${Math.floor((Date.now() - this.current.since) / 1000)}s` : '';
  },

  flash() {
    const el = $('op-status');
    el.classList.remove('flash');
    void el.offsetWidth;
    el.classList.add('flash');
  },

  syncBusy() {
    const busy = !!this.current;
    document.body.classList.toggle('busy', busy);
    const why = busy ? `Wait: ${this.current.label} is running` : '';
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

  showService(e, name, opener) { this.show(e, `service ${name}`, Actions.service(name), opener); },
  showTarget(e, name, opener) { this.show(e, `target ${name}`, Actions.target(name), opener); },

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
// API & TOAST
// ══════════════════════════════════════════════════════════════════════
const API = {
  async post(path, params = {}) {
    const query = params.timeout ? `${path.includes('?') ? '&' : '?'}timeout=${params.timeout}` : '';
    let resp;
    try {
      resp = await fetch(`/api${path}${query}`, { method: 'POST' });
    } catch {
      return { result: 'error', error: 'gantry is unreachable' };
    }
    let body = null;
    try { body = await resp.json(); } catch { /* not JSON */ }
    if (resp.ok) return body || { result: 'error', error: 'empty response' };
    return { ...(body || {}), result: body?.result || 'error', error: body?.error || `HTTP ${resp.status}`, status: resp.status };
  },

  async run(op, entity, path, params) {
    const label = `${op} ${entity}`;
    const prev = Op.current;
    if (!prev) Op.set(label, true);
    const res = await this.post(path, params);

    if (res.status === 409) {
      // Another operation holds the server. Say what to do; the indicator
      // follows the event stream, which reports when that operation ends.
      const other = /operation in progress: (.+)$/.exec(res.error || '')?.[1] || 'another operation';
      Op.refused(label);
      Op.flash();
      Toast.show(`Not started: ${label}. Gantry is busy with ${other}; try again when it finishes.`, 'fail');
      return res;
    }
    if (Op.current?.local && Op.current.label === label) {
      Op.finish(label, res.result, res.duration_ms);
      // Another client's operation may have started before this response came.
      if (Op.server && Op.server.label !== label) Op.set(Op.server.label, false, Op.server.since);
    }
    if (res.result === 'ok') {
      Toast.show(`${label}: ok${res.duration_ms ? ` in ${fmtMs(res.duration_ms)}` : ''}`, 'ok');
    } else {
      const ng = res.not_green?.length ? ` Not ready: ${res.not_green.join(', ')}.` : '';
      Toast.show(`${label} ${res.result || 'failed'}: ${res.error || 'see the event list'}.${ng}`, 'fail');
    }
    Inspector.schedule();
    return res;
  },

  startService(n)   { return this.run('start', n, `/start/service/${encodeURIComponent(n)}`, { timeout: 120 }); },
  stopService(n)    { return this.run('stop', n, `/stop/service/${encodeURIComponent(n)}`, {}); },
  restartService(n) { return this.run('restart', n, `/restart/service/${encodeURIComponent(n)}`, { timeout: 120 }); },
  reprobeService(n) { return this.run('reprobe', n, `/reprobe/service/${encodeURIComponent(n)}`, { timeout: 60 }); },
  convergeTarget(n) { return this.run('converge', n, `/converge/target/${encodeURIComponent(n)}`, { timeout: 120 }); },
  reprobeTarget(n)  { return this.run('reprobe', n, `/reprobe/target/${encodeURIComponent(n)}`, { timeout: 60 }); },
  reprobeAll()      { return this.run('reprobe', 'all', '/reprobe/all', { timeout: 60 }); },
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
  ws: null,

  status(cls, text) {
    const el = $('ws-status');
    el.className = cls;
    el.querySelector('.mark').dataset.st = cls === 'connected' ? 'green' : cls === 'disconnected' ? 'red' : 'pending';
    $('ws-text').textContent = text;
  },

  connect() {
    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    this.ws = new WebSocket(`${proto}//${location.host}/api/ws`);

    this.ws.onopen = () => {
      S.wsRetryDelay = 1000;
      this.status('connected', 'connected');
    };

    this.ws.onmessage = (e) => {
      let msg;
      try {
        msg = JSON.parse(e.data);
      } catch (err) {
        console.error('WS parse error:', err);
        return;
      }
      if (msg.type === 'snapshot') {
        applySnapshot(msg);
        if (Array.isArray(msg.events)) Events.replace(msg.events);
        Op.fromServer(msg.current_op ?? null, msg.current_op_since ?? undefined);
        updateView();
        Inspector.schedule();
      } else {
        applyEvent(msg);
        if (msg.category === 'op') Op.onEvent(msg);
        updateView();
        Events.append(msg);
        if (Inspector.relevant(msg)) Inspector.schedule();
      }
    };

    this.ws.onclose = () => {
      this.status('disconnected', `reconnecting in ${Math.round(S.wsRetryDelay / 1000)}s`);
      setTimeout(() => this.connect(), S.wsRetryDelay);
      S.wsRetryDelay = Math.min(S.wsRetryDelay * 2, 30000);
    };

    this.ws.onerror = () => { this.ws.close(); };
  },
};

// ══════════════════════════════════════════════════════════════════════
// PANEL WIRING AND KEYBOARD
// ══════════════════════════════════════════════════════════════════════
function togglePanel(side) {
  const app = $('app');
  const collapsed = app.classList.toggle(`${side}-collapsed`);
  $(`${side}-collapse`).setAttribute('aria-expanded', String(!collapsed));
}
$('left-collapse').addEventListener('click', () => togglePanel('left'));
$('left-close').addEventListener('click', () => togglePanel('left'));
$('right-collapse').addEventListener('click', () => togglePanel('right'));
$('right-close').addEventListener('click', () => togglePanel('right'));

$('event-verbose').addEventListener('change', () => Events.applyFilterAll());
$('event-search').addEventListener('input', () => Events.applyFilterAll());
$('event-clear').addEventListener('click', () => {
  $('event-list').replaceChildren();
  S.events = [];
  $('new-events-btn').hidden = true;
});
$('event-list').addEventListener('scroll', () => {
  const list = $('event-list');
  const atBottom = list.scrollTop + list.clientHeight >= list.scrollHeight - 10;
  S.autoScroll = atBottom;
  if (atBottom) $('new-events-btn').hidden = true;
});
$('new-events-btn').addEventListener('click', () => {
  const list = $('event-list');
  list.scrollTop = list.scrollHeight;
  S.autoScroll = true;
  $('new-events-btn').hidden = true;
});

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

// ══════════════════════════════════════════════════════════════════════
// INIT
// ══════════════════════════════════════════════════════════════════════
async function loadELK() {
  return new Promise((resolve, reject) => {
    if (typeof ELK !== 'undefined') { resolve(); return; }
    const s = document.createElement('script');
    s.src = '/ui/elk.bundled.js';
    s.onload = resolve;
    s.onerror = () => reject(new Error('failed to load the ELK.js layout engine'));
    document.head.appendChild(s);
  });
}

async function init() {
  Zoom.init();
  ContextMenu.init();
  Inspector.init();
  Op.render();
  WS.connect();

  try {
    await loadELK();
    const resp = await fetch('/api/graph');
    if (!resp.ok) throw new Error(`GET /api/graph returned HTTP ${resp.status}`);
    const graph = await resp.json();
    const tgtMap = {};
    for (const t of graph.targets) tgtMap[t.name] = t;
    for (const t of graph.targets) t._direct = directProbesOf(t, tgtMap);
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
