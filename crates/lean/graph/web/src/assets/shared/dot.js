// Graph model (sil.graph.v1) to Graphviz DOT. Pure; runs in browsers and Node.
"use strict";
(function (ns) {
  /** A DOT string literal. */
  const quote = s => '"' + String(s).replace(/\\/g, "\\\\").replace(/"/g, '\\"').replace(/\n/g, "\\n") + '"';

  /**
   * Converts a model ({groups, nodes, edges}) to DOT. Returns the text and
   * `back`, a map from DOT element ids (`g…` groups, `n…` nodes, `e…` edges)
   * to model ids (edge entries map to the edge's index).
   */
  function modelToDot(model) {
    const dotId = new Map(), back = new Map();
    const idOf = (kind, id) => {
      const key = kind + ":" + id;
      if (!dotId.has(key)) { const d = kind[0] + dotId.size; dotId.set(key, d); back.set(d, id); }
      return dotId.get(key);
    };
    const children = new Map();
    const childrenOf = p => { if (!children.has(p)) children.set(p, { groups: [], nodes: [] }); return children.get(p); };
    (model.groups || []).forEach(g => childrenOf(g.parent ?? null).groups.push(g));
    model.nodes.forEach(n => childrenOf(n.parent ?? null).nodes.push(n));

    const lines = [
      "digraph G {",
      'graph [rankdir=BT, fontname="Helvetica", nodesep=0.25, ranksep=0.45, newrank=true];',
      'node [shape=box, style="rounded,filled", fontname="Helvetica", fontsize=11];',
      "edge [arrowsize=0.6, fontsize=9];",
    ];
    const emit = (parent, pad) => {
      for (const g of childrenOf(parent).groups) {
        const d = idOf("group", g.id);
        lines.push(`${pad}subgraph cluster_${d} { id=${quote(d)}; class=${quote(g.class || "")}; label=${quote(g.label)}; style="rounded"; fontsize=10;`);
        emit(g.id, pad + "  ");
        lines.push(`${pad}}`);
      }
      for (const n of childrenOf(parent).nodes) {
        const d = idOf("node", n.id);
        lines.push(`${pad}${d} [id=${quote(d)}, class=${quote(n.class || "")}, label=${quote(n.label)}];`);
      }
    };
    emit(null, "");
    model.edges.forEach((e, i) => {
      const attrs = [`id=${quote("e" + i)}`, `class=${quote(e.class || "")}`];
      if (e.label != null) attrs.push(`label=${quote(e.label)}`);
      if (e.weight) attrs.push(`penwidth=${(1 + Math.log10(e.weight)).toFixed(1)}`);
      lines.push(`${idOf("node", e.from)} -> ${idOf("node", e.to)} [${attrs.join(", ")}];`);
      back.set("e" + i, i);
    });
    lines.push("}");
    return { dot: lines.join("\n"), back };
  }

  Object.assign(ns, { dotQuote: quote, modelToDot });
})(typeof module === "object" ? module.exports : (globalThis.SilGraph ??= {}));
