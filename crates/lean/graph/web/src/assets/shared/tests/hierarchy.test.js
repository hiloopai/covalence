"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const { Hierarchy } = require("../hierarchy.js");

const items = [
  { name: "A.B.c", n: 1 },
  { name: "A.B.d", n: 2 },
  { name: "A.B", n: 4 },     // both an item and a prefix
  { name: "E", n: 8 },
];
const make = () => new Hierarchy(items, { pathOf: x => x.name.split("."), measure: x => ({ n: x.n }), tags: x => [x.name[0]] });

test("every item gets a leaf; prefixes keep their item in a · child", () => {
  const t = make();
  assert.deepEqual(items.map((_, i) => t.leafOf[i].id), ["/A/B/c", "/A/B/d", "/A/B/·", "/E"]);
});

test("measures and tags sum up the tree", () => {
  const t = make();
  assert.deepEqual(t.root.totals, { count: 4, n: 15 });
  assert.deepEqual(t.byId.get("/A").totals, { count: 3, n: 7 });
  assert.deepEqual([...t.root.tags].sort(), ["A", "E"]);
});

test("shown and frontier follow the open set", () => {
  const t = make();
  assert.equal(t.shown(0, new Set([""])).id, "/A");
  assert.equal(t.shown(0, new Set(["", "/A"])).id, "/A/B");
  assert.equal(t.shown(0, new Set(["", "/A", "/A/B"])).id, "/A/B/c");
  assert.deepEqual(t.frontier(new Set(["", "/A"])).map(n => n.id), ["/A/B", "/E"]);
  assert.deepEqual(t.revealing(0).sort(), ["", "/A", "/A/B"]);
});

test("clashing paths never lose an item", () => {
  for (const n of [2, 3, 5]) {
    const t = new Hierarchy(Array.from({ length: n }, () => ({ p: ["x"] })), { pathOf: x => x.p });
    assert.equal(t.root.totals.count, n);
    assert.equal(new Set(t.leafOf).size, n);
  }
});
