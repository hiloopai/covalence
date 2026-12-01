// Headless checks of the viewer (no browser needed): `node --test tests/viewer.test.js`.
//
// 1. app-core.js, the viewer's pure functions.
// 2. With LEAN_GRAPH_BIN set to a built `lean-graph` binary: build a database
//    from the fixture facts, start `lean-graph serve`, check the API, convert
//    the cone model to DOT with sil graph's dot.js, then run the real app.js
//    against the server under a minimal DOM stub (GraphView replaced by a
//    recorder) and check that it draws the requested declaration's cone.
"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { spawn, spawnSync } = require("node:child_process");

const here = __dirname;
const assets = path.join(here, "../src/assets");
const silAssets = path.join(here, "../src/assets/shared");
const fixture = path.join(here, "../../store/tests/fixtures/elgot.facts.json");
const core = require(path.join(assets, "app-core.js"));
const { modelToDot } = require(path.join(silAssets, "dot.js"));

test("cone queries carry the toolbar settings", () => {
  const q = core.coneQuery("A.b", { mode: "proof", reverse: true, fold: false, core: false, type: true, value: false,
    max: 50, subjects: " X, Y ,", trust: "Mathlib.**,Real" });
  assert.deepEqual(q, { name: "A.b", mode: "proof", reverse: 1, fold: "none", core: 0, kinds: "ctor,induct,extends,type",
    max: "50", subjects: "X,Y", trust: "Mathlib.**,Real" });
  assert.equal(core.queryString({ name: "a b" }), "name=a+b");
});

test("formatting and headings", () => {
  assert.equal(core.fmt(3), "3");
  assert.equal(core.fmt(0.012345), "0.0123");
  assert.equal(core.fmt(1234.567), "1234.57");
  assert.match(core.summaryLine({ decls: 1200, modules: 3, edges: 5, meta: { project: "p", commit: "0123456789abc" } }),
    /1,200 declarations · 3 modules · 5 edges · p @ 0123456789/);
  assert.equal(core.coneHeading({ count: 4, by_module: [1, 2], frontier: 1 }, { mode: "statement" }),
    "statement cone: 4 declarations in 2 modules, stopping at 1 trusted");
  assert.match(core.sizeLine({ module: "M", lines: [1, 3], src_bytes: 10, type_size: 2, value_size: 3,
    sizes: { type_tree: 4, value_tree: 5, type_depth: 2, value_depth: 3 } }), /M · lines 1–3 · 10 source bytes/);
});

const bin = process.env.LEAN_GRAPH_BIN;

/** A minimal DOM: enough for dom.js's `h` and app.js. */
function fakeDocument() {
  class El {
    constructor(tag) {
      Object.assign(this, { tagName: tag, children: [], attrs: {}, listeners: {}, value: "", checked: false,
        dataset: {}, hidden: false, textContent: "", classList: { toggle() {} } });
    }
    setAttribute(k, v) { this.attrs[k] = v; }
    addEventListener(k, f) { (this.listeners[k] ??= []).push(f); }
    append(...c) { this.children.push(...c); }
    replaceChildren(...c) { this.children = c; }
    get childElementCount() { return this.children.length; }
    querySelectorAll() { return []; }
    querySelector() { return null; }
  }
  const byId = {};
  const defaults = { mode: { value: "statement" }, max: { value: "120" }, ktype: { checked: true },
    kvalue: { checked: true }, fold: { checked: true } };
  return {
    title: "",
    createElement: t => new El(t),
    getElementById: id => (byId[id] ??= Object.assign(new El("div"), defaults[id] || {})),
    querySelector: () => new El("div"),
    querySelectorAll: () => [],
    byId,
  };
}

test("the server and app.js draw a cone", { skip: !bin && "set LEAN_GRAPH_BIN to a built lean-graph" }, async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "lean-graph-viewer-"));
  const db = path.join(dir, "g.sqlite");
  const ex = spawnSync(bin, ["extract", "--db", db, "--cache", path.join(dir, "cache"), "--facts", fixture], { encoding: "utf8" });
  assert.equal(ex.status, 0, `${bin}: ${ex.error || ""} ${ex.stderr || ""}`);
  const port = 20000 + Math.floor(Math.random() * 20000);
  const server = spawn(bin, ["serve", "--db", db, "--addr", `127.0.0.1:${port}`], { stdio: ["ignore", "ignore", "pipe"] });
  const base = `http://127.0.0.1:${port}`;
  try {
    let up = false;
    for (let i = 0; i < 100 && !up; i++) {
      try { up = (await fetch(base + "/api/summary")).ok; } catch { await new Promise(r => setTimeout(r, 100)); }
    }
    assert.ok(up, "server did not start");
    const get = async p => {
      const r = await fetch(base + p);
      if (!r.ok) assert.fail(`${p}: ${r.status} ${await r.text()}`);
      return r.json();
    };
    const summary = await get("/api/summary");
    assert.ok(summary.decls > 300);
    const hits = await get("/api/search?q=Elgot&limit=50");
    assert.ok(hits.length > 0);
    // A declaration with a non-trivial cone.
    let pick = null, cone = null;
    for (const h of hits) {
      const c = await get("/api/cone?" + core.queryString(core.coneQuery(h.name, { type: true, value: true, max: 60 })));
      if (c.model.nodes.length > 3) { pick = h.name; cone = c; break; }
    }
    assert.ok(pick, "no declaration with a cone");
    const { dot, back } = modelToDot(cone.model);
    assert.match(dot, /^digraph G \{/);
    assert.equal((dot.match(/\{/g) || []).length, (dot.match(/\}/g) || []).length);
    assert.ok([...back.values()].includes(pick));
    const page = await (await fetch(base + "/")).text();
    assert.match(page, /LeanGraph/);

    // app.js itself, against the server.
    const shown = [];
    const document = fakeDocument();
    const ctx = vm.createContext({
      console, URLSearchParams, setTimeout, clearTimeout, document,
      location: { search: "?decl=" + encodeURIComponent(pick) },
      fetch: (url, opts) => fetch(base + url, opts),
    });
    for (const f of [path.join(silAssets, "dom.js"), path.join(assets, "app-core.js")]) {
      vm.runInContext(fs.readFileSync(f, "utf8"), ctx, { filename: f });
    }
    ctx.SilGraph.GraphView = { create: async () => ({ show: (m, o) => shown.push([m, o]), fit() {}, zoom() {} }) };
    vm.runInContext(fs.readFileSync(path.join(assets, "app.js"), "utf8"), ctx, { filename: "app.js" });
    for (let i = 0; i < 100 && !shown.length; i++) await new Promise(r => setTimeout(r, 50));
    assert.equal(shown.length, 1, "app.js drew nothing");
    const [model, opts] = shown[0];
    assert.equal(opts.selected, pick);
    assert.ok(model.nodes.some(n => n.id === pick));
    assert.match(modelToDot(model).dot, /->/);
    assert.match(document.byId["summary"].textContent, /in cone, drawing/);
  } finally {
    server.kill();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
