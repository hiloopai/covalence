"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const { modelToDot, dotQuote } = require("../dot.js");

test("quoting escapes quotes, backslashes and line breaks", () => {
  assert.equal(dotQuote('a"b\\c\nd'), '"a\\"b\\\\c\\nd"');
});

test("groups nest and ids map back to the model", () => {
  const { dot, back } = modelToDot({
    groups: [{ id: "G", label: "group" }, { id: "H", label: "inner", parent: "G" }],
    nodes: [{ id: "a", label: "A", parent: "H", class: "leaf" }, { id: "b", label: "B" }],
    edges: [{ from: "a", to: "b", weight: 10, label: "10", class: "violation" }],
  });
  assert.match(dot, /subgraph cluster_g0 \{[\s\S]*subgraph cluster_g1 \{[\s\S]*n2 \[id="n2", class="leaf", label="A"\];[\s\S]*\}\s*\}/);
  assert.match(dot, /n2 -> n3 \[id="e0", class="violation", label="10", penwidth=2\.0\];/);
  assert.equal(back.get("g0"), "G");
  assert.equal(back.get("n2"), "a");
  assert.equal(back.get("e0"), 0);
});
