// Folding a graph between items onto the visible nodes of a Hierarchy, and
// producing a drawable model (sil.graph.v1). Generic and pure.
"use strict";
(function (ns) {
  /**
   * Aggregates `edges` ([from, to, ...rest] over item indices) between the
   * visible nodes. Each result keeps a count, a count per class and up to
   * `samples` underlying edges.
   */
  function collapseEdges(hierarchy, open, edges, { keep = () => true, classify = () => "", samples = 50 } = {}) {
    const byPair = new Map();
    for (const edge of edges) {
      if (!keep(edge)) continue;
      const x = hierarchy.shown(edge[0], open), y = hierarchy.shown(edge[1], open);
      if (x === y) continue;
      const key = x.id + "\u0000" + y.id;
      if (!byPair.has(key)) byPair.set(key, { from: x, to: y, count: 0, classes: {}, samples: [] });
      const e = byPair.get(key);
      const c = classify(edge);
      e.count++;
      if (c) e.classes[c] = (e.classes[c] || 0) + 1;
      if (e.samples.length < samples) e.samples.push(edge);
    }
    return [...byPair.values()];
  }

  /** Transitive reduction over `{from, to}` edges as a keep-mask; `pin(e)` edges always stay. */
  function reduceMask(edges, pin = () => false) {
    const adj = new Map();
    edges.forEach(e => { if (!adj.has(e.from)) adj.set(e.from, []); adj.get(e.from).push(e.to); });
    const implied = (s, t) => {
      const stack = (adj.get(s) || []).filter(n => n !== t), seen = new Set(stack);
      while (stack.length) {
        const n = stack.pop();
        if (n === t) return true;
        for (const m of adj.get(n) || []) if (m !== s && !seen.has(m)) { seen.add(m); stack.push(m); }
      }
      return false;
    };
    return edges.map(e => pin(e) || !implied(e.from, e.to));
  }

  /**
   * The drawable model for the visible part of `hierarchy`: open nodes become
   * groups, visible nodes become nodes, `edges` (from collapseEdges) become
   * edges. `label(node)`, `nodeClass(node)` and `edgeClass(edge)` style it.
   */
  function frontierModel(hierarchy, open, edges, { title = "", label, groupLabel = label, nodeClass = () => "", edgeClass = () => "" }) {
    const model = { schema: "sil.graph.v1", title, groups: [], nodes: [], edges: [] };
    const parentOf = n => (n.parent && n.parent !== hierarchy.root ? n.parent.id : null);
    const walk = n => n.children.forEach(c => {
      if (open.has(c.id) && c.children.size) {
        model.groups.push({ id: c.id, label: groupLabel(c), parent: parentOf(c) });
        walk(c);
      } else {
        model.nodes.push({ id: c.id, label: label(c), parent: parentOf(c), class: nodeClass(c) });
      }
    });
    walk(hierarchy.root);
    model.edges = edges.map(e => ({ from: e.from.id, to: e.to.id, weight: e.count, label: String(e.count), class: edgeClass(e) }));
    return model;
  }

  Object.assign(ns, { collapseEdges, reduceMask, frontierModel });
})(typeof module === "object" ? module.exports : (globalThis.SilGraph ??= {}));
