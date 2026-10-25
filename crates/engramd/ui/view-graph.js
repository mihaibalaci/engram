"use strict";

// The Knowledge Graph: one level of the graph at a time, on a hand-written Canvas 2D camera.
//
// What the edges are: `imports` — a file's own import statement naming another file, or naming a
// symbol another file declares — and `contains`, a file holding a declaration. There is no
// symbol-to-symbol edge, here or anywhere in this product: Engram never sees a call site, so an
// edge between two symbols would be a claim the data cannot support. The legend on screen says
// this, and the node detail says it again, because this is exactly the view where a reader will
// assume otherwise.
//
// Three structural decisions, each with its reason:
//
//   - **Layout is a pure function of the server-sorted node list.** No force-directed layout: it
//     is iterative, its output depends on its starting conditions, and the same repository would
//     draw differently twice. The grid is deterministic, so the picture is memorable and the
//     spatial index can be built once per load instead of per frame.
//   - **Cluster counts are the server's**, from `files_total` / `descendants_total`, or — when the
//     page provably holds the whole level — a count of the page. A count of a *partial* page
//     would describe the page while looking like it describes the repository, so a partial page is
//     never aggregated: it is reported as partial and the coarser level is offered instead.
//   - **Zoom changes what is drawn, never what is fetched.** Data arrives when the view is
//     activated, when Refresh is pressed, and when the reader descends or ascends a level. A
//     camera gesture issues no request, so there is no way for panning around to re-read a
//     repository.

(() => {
  // §10.3 — camera and level of detail. Every threshold is a named constant.
  const CAMERA_MIN_SCALE = 0.05;
  const CAMERA_MAX_SCALE = 8.0;
  const LOD_REPO_BELOW = 0.25;
  const LOD_MODULE_BELOW = 0.90;
  const LOD_FILE_BELOW = 3.00;
  const LABEL_MIN_SCALE = 0.60;
  const LABEL_MIN_PX = 36;
  const ZOOM_WHEEL_RATE = 0.0015;
  const ZOOM_STEP_CLAMP = [0.80, 1.25];
  const TRANSITION_MS = 240;

  // §10.2 — the nested grid.
  const NODE_W = 120;
  const NODE_H = 28;
  const GUTTER = 12;
  const MODULE_PAD = 24;
  const BOX_HEADER = 18;
  const SYMBOL_NODE_W = 96;
  const SYMBOL_NODE_H = 18;

  // §10.4 — culling and the frame caps.
  const GRID_CELL = 512;
  const MAX_NODES_PER_FRAME = 2000;
  const MAX_EDGES_PER_FRAME = 4000;
  const MAX_LABELS_PER_FRAME = 300;

  const PAN_STEP = 40;
  const PAN_STEP_FAST = 200;
  const PERF_WINDOW = 120;
  const DPR_CAP = 2;

  const KEYS_TEXT =
    "Arrow keys pan, shift and an arrow pans further. Plus and minus zoom. Zero fits the graph. " +
    "Enter descends a level into the focused node, Escape or Backspace ascends. j and k move " +
    "between the focused node's neighbours and children. Slash moves focus to the search box. " +
    "Home focuses the repository root.";

  const LEGEND_TEXT =
    "Edges are imports: a file's own import statement naming another file, or naming a symbol " +
    "another file declares. Call edges are unavailable — Engram never sees a call site, so there " +
    "is no symbol-to-symbol edge here and an import is not a call.";

  const G = {
    level: "file",
    focus: null,
    node: null,          // the ?node= deep link, read in mount()
    depth: 1,
    limit: 2000,
    data: null,
    layout: null,        // { rects, boxes, boxMap, bounds, maxDepth }
    leafById: new Map(), // node id -> its placed rectangle
    index: null,         // Map<cellKey, number[]> over layout.rects
    focusBoxPath: null,  // the directory box the focus names, when it names one
    camera: { x: 0, y: 0, scale: 1 },
    target: null,        // { x, y, scale, from, startedAt }
    focusId: null,
    hoverId: null,
    drag: null,
    dirty: true,
    raf: null,
    frames: [],
    drawn: { nodes: 0, edges: 0, labels: 0, level: "leaves", clusterSum: 0, visibleTotal: 0 },
    perf: new URLSearchParams(location.search).get("debug") === "perf",
    mirrorList: [],      // the focusable entries in the DOM mirror, in their announced order
    mirrorAt: 0,
    // The node j and k have walked to. It is the keyboard's cursor within the focused node's
    // neighbours and children, and it is what Enter descends into — so the documented key
    // sequence reaches a symbol without ever touching a pointer.
    cursorId: null,
    // Set by the key handler, so a load it caused returns focus to the canvas and a load the
    // page caused on mount does not steal focus from wherever the reader was.
    keyboardDriven: false,
  };

  let root = null;
  let headEl = null;
  let noticeEl = null;
  let canvas = null;
  let ctx = null;
  let perfEl = null;
  let captionEl = null;
  let searchEl = null;
  let focusHeading = null;
  let focusDetail = null;
  let neighbourList = null;
  let liveEl = null;
  let tailEl = null;

  // -------------------------------------------------------------------------
  // Ids. The authoritative parser is the Rust one; this reads only what layout needs, and it
  // reads it the same way — `sym:` splits at the LAST '#', because a path may contain one.
  // -------------------------------------------------------------------------

  function idParts(id) {
    if (id === "repo:") return { kind: "repo", path: "" };
    if (id.startsWith("mod:")) return { kind: "mod", path: id.slice(4) };
    if (id.startsWith("file:")) return { kind: "file", path: id.slice(5) };
    if (id.startsWith("sym:")) {
      const rest = id.slice(4);
      const cut = rest.lastIndexOf("#");
      return cut < 0
        ? { kind: "sym", path: rest, name: "" }
        : { kind: "sym", path: rest.slice(0, cut), name: rest.slice(cut + 1) };
    }
    return { kind: "unknown", path: id };
  }

  function dirOf(path) {
    const cut = path.lastIndexOf("/");
    return cut < 0 ? "" : path.slice(0, cut);
  }

  const segments = (path) => (path === "" ? [] : path.split("/"));

  // -------------------------------------------------------------------------
  // Layout: a deterministic bottom-up nested grid
  // -------------------------------------------------------------------------

  function leafShape(node) {
    const p = idParts(node.id);
    if (p.kind === "sym") {
      return { chain: segments(p.path), w: SYMBOL_NODE_W, h: SYMBOL_NODE_H };
    }
    if (p.kind === "repo") return { chain: [], w: NODE_W, h: NODE_H };
    return { chain: segments(dirOf(p.path)), w: NODE_W, h: NODE_H };
  }

  function newBox(path, label, depth) {
    return {
      path, label, depth,
      children: new Map(), leaves: [],
      x: 0, y: 0, w: 0, h: 0, items: [], cols: 1, colW: [0], rowH: [0],
    };
  }

  function sizeBox(box) {
    const kids = [...box.children.values()];
    for (const k of kids) sizeBox(k);
    const items = [
      ...kids.map((k) => ({ kind: "box", ref: k, w: k.w, h: k.h })),
      ...box.leaves.map((l) => ({ kind: "leaf", ref: l, w: l.w, h: l.h })),
    ];
    box.items = items;
    if (!items.length) {
      box.cols = 1; box.colW = [NODE_W + GUTTER]; box.rowH = [NODE_H + GUTTER];
      box.w = NODE_W + 2 * MODULE_PAD;
      box.h = NODE_H + 2 * MODULE_PAD + BOX_HEADER;
      return;
    }
    const cols = Math.max(1, Math.ceil(Math.sqrt(items.length)));
    const rows = Math.ceil(items.length / cols);
    const colW = new Array(cols).fill(0);
    const rowH = new Array(rows).fill(0);
    items.forEach((it, i) => {
      const c = i % cols;
      const r = Math.floor(i / cols);
      colW[c] = Math.max(colW[c], it.w + GUTTER);
      rowH[r] = Math.max(rowH[r], it.h + GUTTER);
    });
    box.cols = cols; box.colW = colW; box.rowH = rowH;
    box.w = colW.reduce((a, b) => a + b, 0) + 2 * MODULE_PAD;
    box.h = rowH.reduce((a, b) => a + b, 0) + 2 * MODULE_PAD + BOX_HEADER;
  }

  function placeBox(box, X, Y, rects, boxes) {
    box.x = X; box.y = Y;
    boxes.push(box);
    const x0 = X + MODULE_PAD;
    const y0 = Y + MODULE_PAD + BOX_HEADER;
    box.items.forEach((it, i) => {
      const c = i % box.cols;
      const r = Math.floor(i / box.cols);
      let dx = 0;
      for (let j = 0; j < c; j++) dx += box.colW[j];
      let dy = 0;
      for (let j = 0; j < r; j++) dy += box.rowH[j];
      if (it.kind === "box") {
        placeBox(it.ref, x0 + dx, y0 + dy, rects, boxes);
      } else {
        it.ref.x = x0 + dx;
        it.ref.y = y0 + dy;
        rects.push(it.ref);
      }
    });
  }

  function buildLayout(data) {
    // At the symbol level a file is a container, not a node — unless nothing declared anything in
    // it, in which case it is drawn as itself rather than silently disappearing.
    const containerFiles = new Set();
    for (const n of data.nodes) {
      const p = idParts(n.id);
      if (p.kind === "sym") containerFiles.add(p.path);
    }

    const root_ = newBox("", "repository", 0);
    const boxMap = new Map([["", root_]]);
    const leaves = [];
    let maxDepth = 0;

    for (const node of data.nodes) {
      const p = idParts(node.id);
      if (p.kind === "file" && containerFiles.has(p.path)) continue;
      const shape = leafShape(node);
      const leaf = {
        id: node.id, node, label: node.label, chain: shape.chain,
        w: shape.w, h: shape.h, x: 0, y: 0,
      };
      leaves.push(leaf);
      maxDepth = Math.max(maxDepth, shape.chain.length);
      let box = root_;
      let path = "";
      for (const seg of shape.chain) {
        path = path === "" ? seg : path + "/" + seg;
        if (!box.children.has(seg)) {
          const child = newBox(path, path, box.depth + 1);
          box.children.set(seg, child);
          boxMap.set(path, child);
        }
        box = box.children.get(seg);
      }
      box.leaves.push(leaf);
    }

    sizeBox(root_);
    const rects = [];
    const boxes = [];
    placeBox(root_, 0, 0, rects, boxes);

    // Server-authored counts where the server has them; a count of the page only when the page
    // provably is the whole level; otherwise no count at all, stated as such.
    const byId = new Map(data.nodes.map((n) => [n.id, n]));
    const pageIsWholeLevel = !data.next_cursor;
    for (const box of boxes) {
      const serverNode = byId.get("mod:" + box.path);
      if (serverNode) {
        box.count = serverNode.files_total;
        box.countBasis = "server";
      } else if (pageIsWholeLevel) {
        box.count = countLeaves(box);
        box.countBasis = "page-is-whole-level";
      } else {
        box.count = null;
        box.countBasis = "unavailable-on-a-partial-page";
      }
    }

    return { rects, boxes, boxMap, root: root_, maxDepth, bounds: { w: root_.w, h: root_.h } };
  }

  function countLeaves(box) {
    let n = box.leaves.length;
    for (const c of box.children.values()) n += countLeaves(c);
    return n;
  }

  // Built once per data load, not per frame.
  function buildIndex(rects) {
    const index = new Map();
    rects.forEach((r, i) => {
      const c0 = Math.floor(r.x / GRID_CELL);
      const c1 = Math.floor((r.x + r.w) / GRID_CELL);
      const r0 = Math.floor(r.y / GRID_CELL);
      const r1 = Math.floor((r.y + r.h) / GRID_CELL);
      for (let cx = c0; cx <= c1; cx++) {
        for (let cy = r0; cy <= r1; cy++) {
          const key = cx + ":" + cy;
          const bucket = index.get(key);
          if (bucket) bucket.push(i);
          else index.set(key, [i]);
        }
      }
    });
    return index;
  }

  // -------------------------------------------------------------------------
  // Camera
  // -------------------------------------------------------------------------

  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));

  function viewport() {
    return { w: canvas.clientWidth || 1, h: canvas.clientHeight || 1 };
  }

  function toWorld(px, py) {
    const v = viewport();
    const c = G.camera;
    return { x: (px - v.w / 2) / c.scale + c.x, y: (py - v.h / 2) / c.scale + c.y };
  }

  function fit(animate) {
    if (!G.layout) return;
    const v = viewport();
    const b = G.layout.bounds;
    const scale = clamp(Math.min(v.w / b.w, v.h / b.h) * 0.9, CAMERA_MIN_SCALE, CAMERA_MAX_SCALE);
    moveTo({ x: b.w / 2, y: b.h / 2, scale }, animate);
  }

  // A transition sets a target the render loop interpolates towards. Any input retargets instead
  // of queueing, so no gesture is ever blocked by an animation in flight.
  function moveTo(camera, animate) {
    if (!animate) {
      G.camera = { ...camera };
      G.target = null;
    } else {
      G.target = { ...camera, from: { ...G.camera }, startedAt: performance.now() };
    }
    G.dirty = true;
    schedule();
  }

  function zoomAt(px, py, factor) {
    const before = toWorld(px, py);
    const scale = clamp(G.camera.scale * factor, CAMERA_MIN_SCALE, CAMERA_MAX_SCALE);
    G.target = null;
    G.camera.scale = scale;
    const after = toWorld(px, py);
    G.camera.x += before.x - after.x;
    G.camera.y += before.y - after.y;
    G.dirty = true;
    schedule();
  }

  function zoomCentre(factor) {
    const v = viewport();
    zoomAt(v.w / 2, v.h / 2, factor);
  }

  // -------------------------------------------------------------------------
  // Per-frame selection: cull, then aggregate upward into counted clusters
  // -------------------------------------------------------------------------

  function visibleRect() {
    const v = viewport();
    const c = G.camera;
    const halfW = v.w / (2 * c.scale) + NODE_W;
    const halfH = v.h / (2 * c.scale) + NODE_H;
    return { x0: c.x - halfW, y0: c.y - halfH, x1: c.x + halfW, y1: c.y + halfH };
  }

  function candidates(rect) {
    const out = [];
    if (!G.index) return out;
    const c0 = Math.floor(rect.x0 / GRID_CELL);
    const c1 = Math.floor(rect.x1 / GRID_CELL);
    const r0 = Math.floor(rect.y0 / GRID_CELL);
    const r1 = Math.floor(rect.y1 / GRID_CELL);
    const seen = new Set();
    for (let cx = c0; cx <= c1; cx++) {
      for (let cy = r0; cy <= r1; cy++) {
        const bucket = G.index.get(cx + ":" + cy);
        if (!bucket) continue;
        for (const i of bucket) {
          if (seen.has(i)) continue;
          seen.add(i);
          const r = G.layout.rects[i];
          if (r.x + r.w < rect.x0 || r.x > rect.x1 || r.y + r.h < rect.y0 || r.y > rect.y1) continue;
          out.push(r);
        }
      }
    }
    return out;
  }

  // The aggregation depth the scale asks for, before the frame cap has its say.
  function depthForScale(scale) {
    if (scale < LOD_REPO_BELOW) return 1;
    if (scale < LOD_MODULE_BELOW) return 2;
    return null;    // leaves — files at the file level, symbols at the symbol level
  }

  function drawSet() {
    const rect = visibleRect();
    const leaves = candidates(rect);
    let depth = depthForScale(G.camera.scale);

    // Either the scale asked for clusters, or there are more nodes in view than the frame cap
    // allows. Either way the answer is to aggregate upward, never to truncate silently.
    if (depth === null && leaves.length <= MAX_NODES_PER_FRAME) {
      return { kind: "leaves", items: leaves, visibleTotal: leaves.length, clusterSum: 0, depth: null };
    }
    if (depth === null) depth = Math.max(1, G.layout.maxDepth - 1);

    for (;;) {
      const clusters = new Map();
      const loose = [];
      for (const leaf of leaves) {
        if (leaf.chain.length < depth) { loose.push(leaf); continue; }
        const key = leaf.chain.slice(0, depth).join("/");
        if (!clusters.has(key)) clusters.set(key, G.layout.boxMap.get(key));
      }
      const items = [...clusters.values()].filter(Boolean);
      if (items.length + loose.length <= MAX_NODES_PER_FRAME || depth <= 1) {
        let sum = 0;
        for (const b of items) if (b.count !== null) sum += b.count;
        return {
          kind: "clusters", items, loose, depth,
          visibleTotal: leaves.length, clusterSum: sum,
        };
      }
      depth -= 1;
    }
  }

  function drawnKeyOf(set, leaf) {
    if (set.kind === "leaves") return leaf.id;
    if (leaf.chain.length < set.depth) return leaf.id;
    return "box:" + leaf.chain.slice(0, set.depth).join("/");
  }

  // -------------------------------------------------------------------------
  // Drawing
  // -------------------------------------------------------------------------

  function resize() {
    const dpr = Math.min(window.devicePixelRatio || 1, DPR_CAP);
    const v = viewport();
    canvas.width = Math.max(1, Math.floor(v.w * dpr));
    canvas.height = Math.max(1, Math.floor(v.h * dpr));
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    G.dirty = true;
    schedule();
  }

  function schedule() {
    if (G.raf !== null) return;
    G.raf = requestAnimationFrame(frame);
  }

  function frame() {
    G.raf = null;
    const started = performance.now();

    if (G.target) {
      const t = clamp((started - G.target.startedAt) / TRANSITION_MS, 0, 1);
      const e = 1 - Math.pow(1 - t, 3);
      const f = G.target.from;
      G.camera = {
        x: f.x + (G.target.x - f.x) * e,
        y: f.y + (G.target.y - f.y) * e,
        scale: f.scale + (G.target.scale - f.scale) * e,
      };
      if (t >= 1) G.target = null;
      G.dirty = true;
    }

    if (G.dirty) {
      paint();
      G.dirty = false;
    }

    const elapsed = performance.now() - started;
    G.frames.push(elapsed);
    if (G.frames.length > PERF_WINDOW) G.frames.shift();
    if (G.perf) paintPerf();
    if (G.target) schedule();
  }

  function worldToScreen(x, y) {
    const v = viewport();
    const c = G.camera;
    return { x: (x - c.x) * c.scale + v.w / 2, y: (y - c.y) * c.scale + v.h / 2 };
  }

  function paint() {
    const v = viewport();
    ctx.clearRect(0, 0, v.w, v.h);
    if (!G.layout) return;

    const set = drawSet();
    const c = G.camera;

    // Directory outlines, for orientation. Only the boxes in view, and only while they are big
    // enough on screen to be anything other than noise.
    ctx.lineWidth = 1;
    ctx.strokeStyle = "#20252f";
    for (const box of G.layout.boxes) {
      if (box.w * c.scale < 24) continue;
      const p = worldToScreen(box.x, box.y);
      const w = box.w * c.scale;
      const h = box.h * c.scale;
      if (p.x + w < 0 || p.y + h < 0 || p.x > v.w || p.y > v.h) continue;
      ctx.strokeRect(p.x, p.y, w, h);
    }

    // Which key each drawn thing has, so edges can be mapped through the aggregation.
    const rects = new Map();
    if (set.kind === "leaves") {
      for (const leaf of set.items) rects.set(leaf.id, { rect: leaf, label: leaf.label, leaf });
    } else {
      for (const box of set.items) {
        rects.set("box:" + box.path, { rect: box, label: box.label, box });
      }
      for (const leaf of set.loose) rects.set(leaf.id, { rect: leaf, label: leaf.label, leaf });
    }

    // Edges, mapped through the aggregation and summed. Both endpoints must be drawn.
    const edgeWeights = new Map();
    let edgesConsidered = 0;
    if (G.data) {
      for (const e of G.data.edges) {
        const fromLeaf = G.leafById.get(e.from);
        const toLeaf = G.leafById.get(e.to);
        if (!fromLeaf || !toLeaf) continue;
        const a = drawnKeyOf(set, fromLeaf);
        const b = drawnKeyOf(set, toLeaf);
        if (a === b) continue;
        if (!rects.has(a) || !rects.has(b)) continue;
        edgesConsidered += 1;
        const key = a + "\u0000" + b;
        const prev = edgeWeights.get(key);
        if (prev) prev.weight += e.weight;
        else edgeWeights.set(key, { a, b, weight: e.weight, kind: e.kind });
      }
    }
    let edges = [...edgeWeights.values()];
    const edgesTotal = edges.length;
    if (edges.length > MAX_EDGES_PER_FRAME) {
      edges.sort((x, y) => (y.weight - x.weight) || (x.a < y.a ? -1 : x.a > y.a ? 1 : (x.b < y.b ? -1 : 1)));
      edges = edges.slice(0, MAX_EDGES_PER_FRAME);
    }

    ctx.strokeStyle = "#39465e";
    for (const e of edges) {
      const from = rects.get(e.a).rect;
      const to = rects.get(e.b).rect;
      const p = worldToScreen(from.x + from.w / 2, from.y + from.h / 2);
      const q = worldToScreen(to.x + to.w / 2, to.y + to.h / 2);
      ctx.lineWidth = Math.min(1 + Math.log2(e.weight), 6);
      ctx.beginPath();
      ctx.moveTo(p.x, p.y);
      ctx.lineTo(q.x, q.y);
      ctx.stroke();
    }

    // Nodes.
    for (const [key, entry] of rects) {
      const r = entry.rect;
      const p = worldToScreen(r.x, r.y);
      const w = Math.max(1, r.w * c.scale);
      const h = Math.max(1, r.h * c.scale);
      const isFocus = entry.leaf
        ? entry.leaf.id === G.focusId
        : key === "box:" + (G.focusBoxPath === null ? "\u0000" : G.focusBoxPath);
      ctx.fillStyle = entry.box ? "#1b2433" : (isFocus ? "#2a3a58" : "#1d2535");
      ctx.strokeStyle = isFocus ? "#7aa2f7" : "#2b3345";
      ctx.lineWidth = isFocus ? 2 : 1;
      ctx.fillRect(p.x, p.y, w, h);
      ctx.strokeRect(p.x, p.y, w, h);
    }

    // Labels last, and only when they can be read. `fillText` is the expensive call, so this is
    // where the per-frame label cap earns its keep.
    let labels = 0;
    if (c.scale >= LABEL_MIN_SCALE) {
      const ordered = [...rects.values()].sort((a, b) => {
        const da = a.box ? (a.box.count || 0) : (a.leaf.node.degree || 0);
        const db = b.box ? (b.box.count || 0) : (b.leaf.node.degree || 0);
        return db - da;
      });
      ctx.fillStyle = "#c8cedb";
      ctx.font = "11px ui-monospace, SFMono-Regular, Menlo, monospace";
      ctx.textBaseline = "middle";
      for (const entry of ordered) {
        if (labels >= MAX_LABELS_PER_FRAME) break;
        const r = entry.rect;
        const w = r.w * c.scale;
        if (w < LABEL_MIN_PX) continue;
        const p = worldToScreen(r.x, r.y);
        // Every string drawn on this canvas goes through sanitiseLabel first: paths and symbol
        // names come from the repository, and a bidi override in one of them would make a label
        // read as a different path than it is.
        const text = entry.box
          ? sanitiseLabel(entry.box.label) +
            (entry.box.count === null
              ? "  (count unavailable on a partial page)"
              : "  \u00d7" + entry.box.count)
          : sanitiseLabel(entry.label);
        ctx.fillText(text, p.x + 5, p.y + Math.min(r.h * c.scale, NODE_H * c.scale) / 2, Math.max(8, w - 8));
        labels += 1;
      }
    }

    G.drawn = {
      nodes: rects.size,
      edges: edges.length,
      labels,
      level: set.kind === "leaves" ? "leaves" : "clusters at depth " + set.depth,
      clusterSum: set.clusterSum,
      visibleTotal: set.visibleTotal,
      edgesTotal,
      edgesConsidered,
    };
    updateCaption(set, edges.length, edgesTotal);
  }

  function paintPerf() {
    if (!perfEl) return;
    const sorted = G.frames.slice().sort((a, b) => a - b);
    const at = (q) => (sorted.length ? sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * q))] : 0);
    perfEl.textContent =
      "frame p50 " + at(0.5).toFixed(2) + " ms  p95 " + at(0.95).toFixed(2) + " ms\n" +
      "scale " + G.camera.scale.toFixed(3) + "   " + G.drawn.level + "\n" +
      "drawn nodes " + G.drawn.nodes + "  edges " + G.drawn.edges + "  labels " + G.drawn.labels + "\n" +
      "cluster count sum " + G.drawn.clusterSum + "  of level total " +
      (G.data ? G.data.totals.nodes_at_level : "—");
  }

  function updateCaption(set, edgesDrawn, edgesTotal) {
    if (!captionEl || !G.data) return;
    const t = G.data.totals;
    // A total counted from an incomplete read says so beside the number (G7).
    const least = t.lower_bound ? "at least " : "";
    const parts = [
      "Showing " + G.drawn.nodes + " drawn item(s) for " + set.visibleTotal +
      " node(s) in view, of " + t.nodes_returned + " loaded and " + least + t.nodes_at_level +
      " at the " + G.data.level + " level in this repository.",
      "Edges: " + edgesDrawn + " drawn of " + edgesTotal + " in view, " + t.edges_returned +
      " loaded, " + least + t.edges_at_level + " at this level" +
      (t.lower_bound ? " — " + LOWER_BOUND + "." : "."),
    ];
    if (G.data.edges_truncated) {
      parts.push(G.data.level === "symbol"
        ? "Importers were looked up from the first " + G.data.edge_limit_applied +
          " import edges into these files (limit reached); later files may have more."
        : "Import edges are drawn from the first " + G.data.edge_limit_applied +
          " (limit reached); the totals count all of them.");
    }
    if (set.kind === "clusters") {
      parts.push("Aggregated into directory clusters at depth " + set.depth +
        "; each cluster's count is the repository-wide file count, not a count of this page.");
    }
    if (G.data.next_cursor) {
      parts.push("This page is partial, so nothing here is aggregated from a sample: " +
        t.nodes_returned + " of " + t.nodes_at_level + " nodes are loaded. Descend into a " +
        "directory to load the rest.");
    }
    captionEl.textContent = parts.join(" ");
    canvas.setAttribute("aria-label",
      "Knowledge graph, " + G.data.level + " level. " + G.drawn.nodes + " item(s) drawn, " +
      t.nodes_returned + " node(s) and " + t.edges_returned + " edge(s) loaded, of " + least +
      t.nodes_at_level + " node(s) and " + t.edges_at_level + " edge(s) at this level. " +
      "Edges are imports, not calls.");
  }

  // -------------------------------------------------------------------------
  // The accessible DOM mirror (§10.6)
  // -------------------------------------------------------------------------

  function nodeById(id) {
    return G.data ? G.data.nodes.find((n) => n.id === id) || null : null;
  }

  function relationOf(edge, id) {
    if (edge.kind === "contains") {
      return edge.from === id ? "declares this" : "is declared in this file";
    }
    const names = edge.symbols_known && edge.symbols.length
      ? ", naming " + edge.symbols.map((s) => sanitiseLabel(s)).join(", ")
      : ", names unknown — a glob, namespace or package import";
    return (edge.from === id ? "this file imports it" : "imports this file") +
      (edge.how ? " (resolved as " + edge.how + ")" : "") + names;
  }

  function announce(text) {
    if (liveEl) liveEl.textContent = text;
  }

  function rebuildMirror() {
    if (!G.data) return;
    const id = G.focusId;
    const node = id ? nodeById(id) : null;
    const label = node ? sanitiseLabel(node.label, Infinity) : "nothing focused";

    // A directory the current level does not return as a node of its own — the file level returns
    // files, and their directories are drawn from their paths. It is still focusable, and its
    // files are still its children, so the mirror has to describe it rather than go blank.
    const boxPath = id && idParts(id).kind === "mod" ? idParts(id).path : null;
    const box = !node && boxPath !== null && G.layout ? G.layout.boxMap.get(boxPath) : null;

    focusHeading.textContent = node
      ? label + " — " + node.level
      : (box
        ? sanitiseLabel(box.path, Infinity) + " — directory"
        : "No node focused. Use the search box or press Home.");

    if (box) {
      focusDetail.textContent =
        (box.count === null
          ? "File count unavailable on a partial page. "
          : box.count + " file(s) beneath it. ") +
        box.leaves.length + " item(s) directly inside, " + box.children.size +
        " subdirectory(ies). Edges are imports; call edges are unavailable.";
    } else if (node) {
      const inbound = G.data.edges.filter((e) => e.to === id);
      const outbound = G.data.edges.filter((e) => e.from === id);
      const children = G.data.nodes.filter((n) => n.parent === id);
      focusDetail.textContent =
        inbound.length + " item(s) point at this. It points at " + outbound.length + ". " +
        children.length + " child item(s). " +
        (node.files_total ? node.files_total + " file(s) beneath it. " : "") +
        "Edges are imports; call edges are unavailable.";
    } else {
      focusDetail.textContent = "";
    }

    // One focusable button per neighbour AND per child, with an accessible name and a described-by
    // relation. Rebuilt as focus moves, which is what makes every node reachable without a pointer.
    const entries = [];
    if (box) {
      for (const child of box.children.values()) {
        entries.push({
          id: "mod:" + child.path, label: child.path, level: "directory",
          relation: "subdirectory of the focused directory",
        });
      }
      for (const leaf of box.leaves) {
        entries.push({
          id: leaf.id, label: leaf.label, level: leaf.node.level,
          relation: "inside the focused directory",
        });
      }
    } else if (node) {
      for (const e of G.data.edges) {
        if (e.from !== id && e.to !== id) continue;
        const otherId = e.from === id ? e.to : e.from;
        const other = nodeById(otherId);
        if (!other) continue;
        entries.push({ id: otherId, label: other.label, relation: relationOf(e, id), level: other.level });
      }
      for (const child of G.data.nodes.filter((n) => n.parent === id)) {
        entries.push({
          id: child.id, label: child.label, level: child.level,
          relation: "child of the focused node",
        });
      }
    }

    neighbourList.replaceChildren();
    G.mirrorList = entries;
    G.mirrorAt = 0;
    entries.forEach((entry, i) => {
      const describedBy = "kg-rel-" + i;
      const button = el("button", {
        type: "button",
        "aria-describedby": describedBy,
      }, sanitiseLabel(entry.label));
      button.addEventListener("click", () => setFocus(entry.id, "list"));
      button.addEventListener("focus", () => { G.mirrorAt = i; });
      neighbourList.append(el("li", {}, button,
        el("span", { class: "note", id: describedBy }, entry.level + ", " + entry.relation)));
    });
    if (!entries.length) {
      neighbourList.append(el("li", { class: "note" }, node
        ? "No neighbours or children at this level."
        : "Nothing focused yet."));
    }
  }

  function setFocus(id, origin) {
    G.focusId = id;
    G.cursorId = null;
    const parts = idParts(id);
    G.focusBoxPath = parts.kind === "mod" ? parts.path : null;
    const leaf = G.leafById.get(id);
    if (leaf) {
      // Zoom in only if the camera is too far out to read anything. On a fresh load that means
      // landing on the focused node's own directory, filled to the viewport — the
      // fit-everything scale on a large repository is all clusters and no labels, which tells a
      // first-time reader nothing about where they are.
      let scale = Math.max(G.camera.scale, LABEL_MIN_SCALE);
      if (origin === "load") {
        const home = G.layout.boxMap.get(leaf.chain.join("/"));
        const v = viewport();
        const fitted = home
          ? Math.min(v.w / home.w, v.h / home.h) * 0.9
          : LOD_MODULE_BELOW;
        scale = clamp(Math.max(fitted, LOD_MODULE_BELOW), CAMERA_MIN_SCALE, CAMERA_MAX_SCALE);
      }
      moveTo({ x: leaf.x + leaf.w / 2, y: leaf.y + leaf.h / 2, scale }, true);
    } else if (G.layout && G.layout.boxMap.has(parts.path)) {
      const box = G.layout.boxMap.get(parts.path);
      moveTo({ x: box.x + box.w / 2, y: box.y + box.h / 2, scale: G.camera.scale }, true);
    }
    rebuildMirror();
    const node = nodeById(id);
    announce("Focused " + sanitiseLabel(id, Infinity) +
      (node ? ", " + node.level : "") +
      ". " + G.mirrorList.length + " neighbour(s) and child item(s) listed.");
    G.dirty = true;
    schedule();
    if (origin === "list") canvas.focus();
  }

  function moveAlongMirror(delta) {
    if (!G.mirrorList.length) {
      announce("Nothing to move to: the focused node has no neighbours or children here.");
      return;
    }
    G.mirrorAt = (G.mirrorAt + delta + G.mirrorList.length) % G.mirrorList.length;
    const entry = G.mirrorList[G.mirrorAt];
    G.cursorId = entry.id;
    const button = neighbourList.querySelectorAll("button")[G.mirrorAt];
    if (button) button.focus();
    announce(sanitiseLabel(entry.label) + ", " + entry.relation +
      ". Enter descends into it.");
    const leaf = G.leafById.get(entry.id);
    if (leaf) {
      moveTo({ x: leaf.x + leaf.w / 2, y: leaf.y + leaf.h / 2, scale: G.camera.scale }, true);
    }
  }

  // -------------------------------------------------------------------------
  // Descend, ascend, search
  // -------------------------------------------------------------------------

  // Into whatever j and k walked to, or the focused node when they have not moved.
  function descend() {
    const id = G.cursorId || G.focusId;
    if (!id) {
      announce("Nothing focused, so there is nothing to descend into.");
      return;
    }
    const p = idParts(id);
    if (p.kind === "mod") {
      load({ level: "file", focus: id });
    } else if (p.kind === "file") {
      load({ level: "symbol", focus: id });
    } else if (p.kind === "repo") {
      load({ level: "module", focus: null });
    } else {
      announce("A symbol is the deepest level there is.");
    }
  }

  function ascend() {
    if (G.level === "symbol") {
      const p = G.focus ? idParts(G.focus) : { kind: "repo", path: "" };
      const dir = dirOf(p.path);
      load({ level: "file", focus: dir ? "mod:" + dir : null });
      return;
    }
    if (G.level === "file") {
      load({ level: "module", focus: null });
      return;
    }
    if (G.level === "module") {
      load({ level: "repo", focus: null });
      return;
    }
    announce("Already at the repository level.");
  }

  function runSearch() {
    const needle = searchEl.value.trim().toLowerCase();
    if (!needle) return;
    // Directories first: typing a directory name should land on the directory, so Enter then
    // descends into it. A file or symbol name matches no directory and falls through to the nodes.
    if (G.layout) {
      for (const box of G.layout.boxes) {
        if (box.path && box.path.toLowerCase().includes(needle)) {
          setFocus("mod:" + box.path, "search");
          canvas.focus();
          return;
        }
      }
    }
    const node = G.data.nodes.find((n) => n.id.toLowerCase().includes(needle) ||
      n.label.toLowerCase().includes(needle));
    if (node) {
      setFocus(node.id, "search");
      canvas.focus();
      return;
    }
    announce("Nothing loaded here matches " + sanitiseLabel(needle) + ".");
  }

  // -------------------------------------------------------------------------
  // Input
  // -------------------------------------------------------------------------

  function hitTest(px, py) {
    if (!G.layout) return null;
    const w = toWorld(px, py);
    const key = Math.floor(w.x / GRID_CELL) + ":" + Math.floor(w.y / GRID_CELL);
    const bucket = G.index.get(key) || [];
    for (const i of bucket) {
      const r = G.layout.rects[i];
      if (w.x >= r.x && w.x <= r.x + r.w && w.y >= r.y && w.y <= r.y + r.h) return r;
    }
    // Clustered: the smallest box under the pointer, so clicking a cluster focuses the directory.
    let best = null;
    for (const box of G.layout.boxes) {
      if (!box.path) continue;
      if (w.x >= box.x && w.x <= box.x + box.w && w.y >= box.y && w.y <= box.y + box.h) {
        if (!best || box.depth > best.depth) best = box;
      }
    }
    return best ? { id: "mod:" + best.path, box: best } : null;
  }

  function wireInput(keyHost) {
    canvas.addEventListener("wheel", (e) => {
      e.preventDefault();
      const rect = canvas.getBoundingClientRect();
      const factor = clamp(Math.pow(1 - ZOOM_WHEEL_RATE, e.deltaY), ZOOM_STEP_CLAMP[0], ZOOM_STEP_CLAMP[1]);
      zoomAt(e.clientX - rect.left, e.clientY - rect.top, factor);
    }, { passive: false });

    canvas.addEventListener("pointerdown", (e) => {
      canvas.focus();
      G.drag = { x: e.clientX, y: e.clientY, moved: false };
      canvas.setPointerCapture(e.pointerId);
    });
    canvas.addEventListener("pointermove", (e) => {
      if (!G.drag) return;
      const dx = (e.clientX - G.drag.x) / G.camera.scale;
      const dy = (e.clientY - G.drag.y) / G.camera.scale;
      if (Math.abs(dx) + Math.abs(dy) > 1) G.drag.moved = true;
      G.target = null;
      G.camera.x -= dx;
      G.camera.y -= dy;
      G.drag.x = e.clientX;
      G.drag.y = e.clientY;
      G.dirty = true;
      schedule();
    });
    canvas.addEventListener("pointerup", (e) => {
      const was = G.drag;
      G.drag = null;
      if (was && !was.moved) {
        const rect = canvas.getBoundingClientRect();
        const hit = hitTest(e.clientX - rect.left, e.clientY - rect.top);
        if (hit) setFocus(hit.id, "canvas");
      }
    });
    canvas.addEventListener("dblclick", (e) => {
      const rect = canvas.getBoundingClientRect();
      const hit = hitTest(e.clientX - rect.left, e.clientY - rect.top);
      if (hit) { setFocus(hit.id, "canvas"); descend(); }
    });

    // On the container rather than the canvas, because j and k move DOM focus into the neighbour
    // list — and a keyboard user who has just pressed j must be able to press j again, or Enter,
    // without first finding their way back to the canvas.
    keyHost.addEventListener("keydown", (e) => {
      if (e.target === searchEl) return;
      const step = e.shiftKey ? PAN_STEP_FAST : PAN_STEP;
      switch (e.key) {
        case "+": case "=": zoomCentre(1.25); break;
        case "-": zoomCentre(0.8); break;
        case "0": fit(true); break;
        case "ArrowLeft": G.target = null; G.camera.x -= step; G.dirty = true; schedule(); break;
        case "ArrowRight": G.target = null; G.camera.x += step; G.dirty = true; schedule(); break;
        case "ArrowUp": G.target = null; G.camera.y -= step; G.dirty = true; schedule(); break;
        case "ArrowDown": G.target = null; G.camera.y += step; G.dirty = true; schedule(); break;
        case "Enter": G.keyboardDriven = true; descend(); break;
        case "Escape": case "Backspace": G.keyboardDriven = true; ascend(); break;
        case "j": moveAlongMirror(1); break;
        case "k": moveAlongMirror(-1); break;
        case "/": searchEl.focus(); break;
        case "Home":
          if (nodeById("repo:")) setFocus("repo:", "key");
          else { fit(true); announce("No repository node at this level; fitted the whole graph instead."); }
          break;
        default: return;
      }
      e.preventDefault();
    });

    searchEl.addEventListener("keydown", (e) => {
      if (e.key === "Enter") { e.preventDefault(); e.stopPropagation(); runSearch(); }
      if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); canvas.focus(); }
    });
  }

  // -------------------------------------------------------------------------
  // Loading
  // -------------------------------------------------------------------------

  async function load(request) {
    const req = request || { level: G.level, focus: G.focus };
    noticeEl.replaceChildren();
    if (req.notice) {
      // Carried across the retry below, so the reason the default view is showing survives the
      // request that replaces it. Clearing it here is how a blank canvas with no explanation
      // happens.
      noticeEl.append(banner("warn", req.notice));
    }
    headEl.status.textContent = "loading…";
    try {
      // A deep link sends `focus` and NO level: the daemon derives the level from the id's own
      // prefix, which keeps the Rust parser the only parser of this grammar.
      // depth bounds the walk out from a file, so it is sent only at the file level with a file:
      // or sym: focus; the daemon refuses it anywhere else, where it would change nothing.
      const walks = req.level === "file" && /^(file|sym):/.test(req.focus || "");
      const params = req.deepLink
        ? { focus: req.focus, limit: G.limit }
        : { level: req.level, focus: req.focus, depth: walks ? G.depth : null, limit: G.limit };
      const r = await api("/api/graph" + query(params));
      const g = r.graph;
      G.data = g;
      G.level = g.level;
      G.focus = g.focus;
      G.layout = buildLayout(g);
      G.leafById = new Map(G.layout.rects.map((r2) => [r2.id, r2]));
      G.index = buildIndex(G.layout.rects);
      headEl.status.textContent = "";
      fit(false);
      // The requested node when it is one, otherwise the busiest node at this level: a default
      // focus of "whatever sorted first" lands on an isolated file and leaves the keyboard view
      // with nothing to walk.
      const requested = req.focus && nodeById(req.focus) ? req.focus : null;
      const busiest = g.nodes.length
        ? g.nodes.reduce((best, n) => (n.degree > best.degree ? n : best), g.nodes[0]).id
        : null;
      const chosen = requested || busiest;
      if (chosen) setFocus(chosen, "load");
      else rebuildMirror();
      renderTail();
      announce("Loaded the " + g.level + " level: " + g.nodes.length + " node(s), " +
        g.edges.length + " edge(s).");
      // A load replaces the neighbour list, which takes the browser's focus with it. A keyboard
      // user who pressed Enter must land back on the canvas rather than on the document body,
      // where the next keystroke would go nowhere.
      if (G.keyboardDriven) {
        canvas.focus();
        G.keyboardDriven = false;
      }
    } catch (e) {
      headEl.status.textContent = "";
      // A malformed or unknown deep link is a banner above a usable view, never a blank canvas.
      // The message is handed to the retry so that it survives the retry's own render.
      const notice = e.message + " — showing the default file level instead.";
      if (req.deepLink || req.focus) {
        await load({ level: "file", focus: null, notice });
      } else {
        noticeEl.replaceChildren(banner("warn", notice));
      }
    }
  }

  function renderTail() {
    if (!tailEl || !G.data) return;
    tailEl.replaceChildren(
      el("p", { class: "legend" }, LEGEND_TEXT),
      G.data.derivation ? derivationBlock(G.data.derivation) : el("p", { class: "caption" },
        "No file content was read for this level, so there is no derivation ledger to report."),
      notes(G.data.notes),
      coverageBlock(G.data.coverage));
  }

  function levelControls() {
    const sel = selectBox("level ", [
      { value: "repo", label: "repository" },
      { value: "module", label: "directories" },
      { value: "file", label: "files" },
      { value: "symbol", label: "symbols (needs a focus)" },
    ], G.level, (v) => load({ level: v, focus: v === "symbol" ? G.focusId : null }));

    const search = el("input", { type: "text", id: "kg-search", placeholder: "search loaded nodes" });
    searchEl = search;
    const go = el("button", { type: "button" }, "Find");
    go.addEventListener("click", runSearch);

    const inBtn = el("button", { type: "button", title: "Descend into the focused node (Enter)" }, "Descend");
    inBtn.addEventListener("click", descend);
    const outBtn = el("button", { type: "button", title: "Ascend one level (Escape)" }, "Ascend");
    outBtn.addEventListener("click", ascend);
    const fitBtn = el("button", { type: "button", title: "Reset to fit (0)" }, "Fit");
    fitBtn.addEventListener("click", () => fit(true));

    return el("div", { class: "controls" },
      sel.node, el("label", {}, "find ", search), go, inBtn, outBtn, fitBtn);
  }

  window.EngramViews.graph = {
    mount(host) {
      root = host;
      headEl = viewHead("Knowledge Graph", () => load());
      noticeEl = el("div", {});
      captionEl = el("p", { class: "caption" }, "");
      tailEl = el("div", {});

      canvas = el("canvas", { id: "kg", tabindex: "0", role: "application",
        "aria-label": "Knowledge graph, loading.", "aria-describedby": "kg-keys" });
      perfEl = G.perf ? el("div", { id: "kg-perf" }, "") : null;
      const wrap = el("div", { class: "kg-canvas-wrap" }, canvas);
      if (perfEl) wrap.append(perfEl);

      focusHeading = el("h3", { id: "kg-focus" }, "Nothing focused yet.");
      focusDetail = el("p", { id: "kg-focus-detail", class: "note" }, "");
      neighbourList = el("ul", { id: "kg-neighbours" });
      liveEl = el("div", { id: "kg-live", class: "sr-only", "aria-live": "polite" }, "");

      const keyboard = el("div", { id: "kg-keyboard", role: "group",
        "aria-label": "Knowledge graph, keyboard view" },
        focusHeading, focusDetail,
        el("p", { class: "note" },
          "Every neighbour and every child of the focused node is a button below. j and k walk " +
          "them; Enter descends into the focused node."),
        neighbourList);

      const controls = levelControls();
      const layout = el("div", { class: "kg-layout" }, wrap, keyboard);
      root.append(el("div", { class: "view" },
        headEl.node,
        controls,
        el("p", { id: "kg-keys", class: "sr-only" }, KEYS_TEXT),
        noticeEl,
        layout,
        captionEl,
        liveEl,
        tailEl));

      ctx = canvas.getContext("2d");
      wireInput(layout);
      resize();
      window.addEventListener("resize", resize);

      // The deep link. It survives the token strip in index.html, so reading it here — however
      // late the assets loaded — is safe, and it is the only reader.
      const node = new URLSearchParams(location.search).get("node");
      if (node) {
        G.node = node;
        load({ focus: node, deepLink: true });
      } else {
        load({ level: "file", focus: null });
      }
    },
    refresh() { load(); },
    teardown() {
      window.removeEventListener("resize", resize);
      if (G.raf !== null) { cancelAnimationFrame(G.raf); G.raf = null; }
      root = null; canvas = null; ctx = null; perfEl = null; captionEl = null;
      searchEl = null; focusHeading = null; focusDetail = null; neighbourList = null;
      liveEl = null; tailEl = null; headEl = null; noticeEl = null;
    },
  };
})();
