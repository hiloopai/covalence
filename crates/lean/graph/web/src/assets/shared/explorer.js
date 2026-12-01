// Explorer: drill down through a module inventory (sil.inventory.v1, the
// page's data block) using the generic Hierarchy, collapseEdges and
// frontierModel, drawn by GraphView. Everything specific to modules,
// regions and imports is in this file.
"use strict";
(function () {
  const { h, pageData, bindZoom, Hierarchy, collapseEdges, reduceMask, frontierModel, GraphView } = SilGraph;
  const kilo = n => (n >= 1000 ? Math.round(n / 1000) + "k" : String(n));

  /** The path of a module: region then name, or the name alone. Lean names split on dots. */
  function modulePath(m, mode) {
    const name = /^[\w.']+$/u.test(m.name) ? m.name.split(".") : [m.name];
    return mode === "region" ? [...m.region.split("/"), ...name.slice(name.length > 1 ? 1 : 0)] : name;
  }

  function moduleHierarchy(inventory, mode) {
    return new Hierarchy(inventory.modules, {
      label: inventory.title,
      pathOf: m => modulePath(m, mode),
      measure: m => ({ lines: m.lines, theorems: m.theorems, defs: m.defs }),
      tags: m => [m.region],
    });
  }

  /** The drawable model and edge details for the current state. */
  function view(inventory, hierarchy, open, filters, selected) {
    const regions = new Map(inventory.regions.map(r => [r.name, r]));
    const allowed = (a, b) => { const d = regions.get(a)?.deps; return a === b || !d || d.includes(b); };
    const bad = ([a, b]) => !allowed(inventory.modules[a].region, inventory.modules[b].region);
    let edges = collapseEdges(hierarchy, open, inventory.imports, {
      keep: edge => filters.kinds.has(edge[2])
        && !(filters.skipUmbrella && inventory.modules[edge[0]].umbrella)
        && (!filters.onlyViolations || bad(edge)),
      classify: edge => (bad(edge) ? "violation" : ""),
    }).filter(e => e.count >= filters.min);
    if (filters.touchSelection && selected) edges = edges.filter(e => e.from === selected || e.to === selected);
    if (filters.reduce) {
      const mask = reduceMask(edges.map(e => ({ from: e.from.id, to: e.to.id, bad: !!e.classes.violation })), e => e.bad);
      edges = edges.filter((_, i) => mask[i]);
    }
    const model = frontierModel(hierarchy, open, edges, {
      title: inventory.title,
      label: n => n.name + "\n" + (hierarchy.isLeaf(n) ? `${kilo(n.totals.lines)} lines` : `${n.totals.count} files · ${kilo(n.totals.lines)} lines`),
      groupLabel: n => `${n.name}  (${kilo(n.totals.lines)} lines)`,
      nodeClass: n => [hierarchy.isLeaf(n) ? "leaf" : "", [...n.tags].every(r => regions.get(r)?.moria) ? "moria" : ""].join(" ").trim(),
      edgeClass: e => (e.classes.violation ? "violation" : ""),
    });
    return { model, edges };
  }

  class Explorer {
    constructor(inventory, graphView) {
      this.inventory = inventory;
      this.graphView = graphView;
      this.mode = "region";
      this.panel = document.getElementById("panel");
      this.setUp();
      this.rebuild();
    }

    setUp() {
      const inv = this.inventory;
      document.getElementById("title").textContent = inv.title;
      document.getElementById("subtitle").textContent = `${inv.modules.length} modules · ${inv.imports.length} imports · ${inv.source.label}`;
      document.getElementById("kinds").append(...inv.kinds.map((name, k) =>
        h("label", {}, h("input", { type: "checkbox", name: "kind", value: k, checked: true }), " ", h("code", {}, name))));
      document.getElementById("module-names").append(...inv.modules.map(m => h("option", { value: m.name })));
      this.panel.addEventListener("change", ev => {
        if (ev.target.name === "mode") { this.mode = ev.target.value; this.rebuild(); }
        else if (ev.target.id === "search") this.revealModule(inv.modules.findIndex(m => m.name === ev.target.value));
        else this.render();
      });
      this.panel.querySelector("[data-action=close-all]").addEventListener("click", () => { this.open = new Set([""]); this.render(); });
      this.panel.querySelector("[data-action=open-level]").addEventListener("click", () => {
        this.hierarchy.frontier(this.open).forEach(n => n.children.size && this.open.add(n.id));
        this.render();
      });
      bindZoom(document.querySelector("#main .toolbar"), this.graphView);
      this.graphView.callbacks = {
        onNode: (id, ev) => this.clickNode(this.hierarchy.byId.get(id), ev),
        onGroup: id => this.closeGroup(this.hierarchy.byId.get(id)),
        onEdge: i => this.showEdge(this.edges[i]),
      };
      this.graphView.element.classList.add("interactive");
    }

    filters() {
      const field = name => this.panel.querySelector(`[name=${name}]`);
      return {
        kinds: new Set([...this.panel.querySelectorAll("[name=kind]:checked")].map(x => +x.value)),
        skipUmbrella: field("skipUmbrella").checked,
        onlyViolations: field("onlyViolations").checked,
        touchSelection: field("touchSelection").checked,
        reduce: field("reduce").checked,
        min: +field("min").value || 1,
      };
    }

    rebuild() {
      this.hierarchy = moduleHierarchy(this.inventory, this.mode);
      this.open = new Set([""]);
      this.selected = null;
      this.render();
      this.graphView.fit();
    }

    render() {
      const { model, edges } = view(this.inventory, this.hierarchy, this.open, this.filters(), this.selected);
      this.edges = edges;
      const bad = edges.filter(e => e.classes.violation).length;
      document.getElementById("count").textContent =
        `${model.nodes.length} nodes · ${edges.length} edges` + (bad ? ` · ${bad} against declared dependencies` : "");
      if (model.nodes.length > 600) {
        this.graphView.canvas.textContent = `${model.nodes.length} nodes is too many to lay out; close some groups.`;
        return;
      }
      this.graphView.show(model, { selected: this.selected?.id, anchor: this.anchor ?? this.selected?.id });
      this.anchor = null;
    }

    clickNode(node, ev) {
      if (node.children.size && !ev.shiftKey) this.open.add(node.id);
      this.anchor = node.id;
      this.select(node);
    }

    closeGroup(node) {
      const close = n => { this.open.delete(n.id); n.children.forEach(close); };
      close(node);
      this.anchor = node.id;
      this.select(node);
    }

    select(node) {
      this.selected = node;
      this.render();
      this.showNode(node);
    }

    revealModule(i) {
      if (i < 0) return;
      this.hierarchy.revealing(i).forEach(id => this.open.add(id));
      this.select(this.hierarchy.leafOf[i]);
      this.graphView.reveal();
    }

    moduleLink(i) {
      return h("a", { onclick: () => this.revealModule(i) }, this.inventory.modules[i].name);
    }

    showNode(n) {
      const inv = this.inventory, t = n.totals;
      const parts = [
        h("div", {}, h("b", {}, this.hierarchy.pathTo(n).map(x => x.name).join(" › ") || inv.title)),
        h("div", { class: "muted" }, `${t.count} files · ${t.lines} lines · ${t.theorems} theorems · ${t.defs} definitions`),
        h("div", { class: "muted" }, "regions: " + [...n.tags].join(", ")),
      ];
      if (n.item !== undefined) {
        const m = inv.modules[n.item];
        parts.push(h("div", { style: "margin-top:6px" }, h("code", {}, m.name), h("br"),
          h("a", { href: inv.source.url.replace("{path}", m.path), target: "_blank", rel: "noopener" }, "source"),
          " · ", h("code", {}, m.path)));
        const list = (title, rows, other) => [h("h2", {}, `${title} (${rows.length})`),
          h("ul", {}, rows.slice(0, 300).map(r => h("li", {}, this.moduleLink(other(r)), " ", h("span", { class: "muted" }, inv.kinds[r[2]]))))];
        parts.push(...list("Imports", inv.imports.filter(r => r[0] === n.item), r => r[1]));
        parts.push(...list("Imported by", inv.imports.filter(r => r[1] === n.item), r => r[0]));
      } else {
        const children = [...n.children.values()].sort((a, b) => b.totals.lines - a.totals.lines);
        parts.push(h("h2", {}, `Children (${children.length})`),
          h("ul", {}, children.slice(0, 100).map(c => h("li", {}, c.name, " ", h("span", { class: "muted" }, kilo(c.totals.lines))))),
          h("div", { class: "row" },
            h("button", { onclick: () => { this.open.add(n.id); this.render(); } }, "Open"),
            h("button", { onclick: () => this.closeGroup(n) }, "Close")));
      }
      this.details(parts);
    }

    showEdge(e) {
      const inv = this.inventory, bad = e.classes.violation || 0;
      this.details([
        h("div", {}, h("b", {}, `${e.from.name} → ${e.to.name}`)),
        h("div", { class: "muted" }, `${e.count} imports` + (bad ? `, ${bad} against declared dependencies` : "")),
        h("ul", {}, e.samples.map(([a, b, k]) => h("li", {}, this.moduleLink(a), " → ", this.moduleLink(b), " ", h("span", { class: "muted" }, inv.kinds[k])))),
        e.count > e.samples.length ? h("div", { class: "muted" }, `first ${e.samples.length} shown`) : null,
      ]);
    }

    details(parts) {
      const el = document.getElementById("details");
      el.className = "";
      el.replaceChildren(...parts);
    }
  }

  (async () => {
    const inventory = pageData("sil.inventory.v1");
    try {
      new Explorer(inventory, await GraphView.create(document.getElementById("view")));
    } catch (e) {
      document.getElementById("view").textContent = "Could not load the layout engine (needs network access to cdn.jsdelivr.net): " + e;
      throw e;
    }
  })();
})();
