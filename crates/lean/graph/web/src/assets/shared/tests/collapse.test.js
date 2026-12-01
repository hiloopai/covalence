"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const { Hierarchy } = require("../hierarchy.js");
const { collapseEdges, reduceMask, frontierModel } = require("../collapse.js");

const items = ["P.a", "P.b", "Q.c", "Q.d"].map(name => ({ name }));
const tree = new Hierarchy(items, { pathOf: x => x.name.split(".") });
const edges = [[0, 2, "k"], [1, 2, "k"], [1, 3, "bad"], [0, 1, "k"]];

test("edges fold onto visible nodes, dropping internal ones", () => {
  const out = collapseEdges(tree, new Set([""]), edges, { classify: e => (e[2] === "bad" ? "violation" : "") });
  assert.equal(out.length, 1);
  assert.equal(out[0].from.id, "/P");
  assert.equal(out[0].to.id, "/Q");
  assert.equal(out[0].count, 3);
  assert.deepEqual(out[0].classes, { violation: 1 });
});

test("opening a group splits its edges; keep filters edges", () => {
  const out = collapseEdges(tree, new Set(["", "/P"]), edges, { keep: e => e[2] === "k" });
  assert.deepEqual(out.map(e => [e.from.id, e.to.id, e.count]), [["/P/a", "/Q", 1], ["/P/b", "/Q", 1], ["/P/a", "/P/b", 1]]);
});

test("reduction drops implied edges but keeps pinned ones", () => {
  const e = [{ from: "a", to: "b" }, { from: "b", to: "c" }, { from: "a", to: "c" }, { from: "a", to: "c", pin: true }];
  assert.deepEqual(reduceMask(e, x => x.pin), [true, true, false, true]);
});

test("open groups become groups; the rest become nodes", () => {
  const open = new Set(["", "/P"]);
  const m = frontierModel(tree, open, collapseEdges(tree, open, edges), { label: n => n.name, nodeClass: n => (n.children.size ? "" : "leaf") });
  assert.equal(m.schema, "sil.graph.v1");
  assert.deepEqual(m.groups, [{ id: "/P", label: "P", parent: null }]);
  assert.deepEqual(m.nodes.map(n => [n.id, n.parent, n.class]), [["/P/a", "/P", "leaf"], ["/P/b", "/P", "leaf"], ["/Q", null, ""]]);
});
