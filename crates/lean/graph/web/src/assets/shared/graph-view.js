// GraphView: draws a graph model (sil.graph.v1) with Graphviz compiled to
// WebAssembly, with zoom, click callbacks reporting model ids, a stable
// anchor across re-layouts and animated transitions. Needs dot.js and the
// global `Viz` (@viz-js/viz). Usage:
//
//   const view = await SilGraph.GraphView.create(element, { onNode, onGroup, onEdge });
//   view.show(model, { selected, anchor });
"use strict";
(function (ns) {
  class GraphView {
    /** Loads the layout engine once, then returns a view mounted in `element`. */
    static async create(element, callbacks = {}) {
      GraphView.viz ??= await Viz.instance();
      return new GraphView(element, callbacks);
    }

    constructor(element, { onNode, onGroup, onEdge } = {}) {
      this.element = element;
      this.element.classList.add("graph-view");
      if (onNode || onGroup || onEdge) this.element.classList.add("interactive");
      this.callbacks = { onNode, onGroup, onEdge };
      this.canvas = document.createElement("div");
      this.canvas.className = "canvas";
      this.element.replaceChildren(this.canvas);
      this.scale = 1;
    }

    /**
     * Lays out and shows `model`. `selected` (a node id) gets the `selected` class.
     * `anchor` (a node or group id, usually what was just clicked) stays at the
     * same place on screen, and boxes glide from their previous positions; new
     * boxes grow out of the anchor.
     */
    show(model, { selected = null, anchor = null } = {}) {
      const before = this.positions();
      const { dot, back } = ns.modelToDot(model);
      const svg = GraphView.viz.renderSVGElement(dot);
      this.svg = svg;
      this.back = back;
      this.size = { w: svg.width.baseVal.value, h: svg.height.baseVal.value };
      this.canvas.replaceChildren(svg);
      const { onNode, onGroup, onEdge } = this.callbacks;
      svg.querySelectorAll("g.node").forEach(el => {
        const id = back.get(el.id);
        if (id === selected) el.classList.add("selected");
        if (onNode) el.addEventListener("click", ev => onNode(id, ev));
      });
      if (onGroup) svg.querySelectorAll("g.cluster").forEach(el => el.addEventListener("click", ev => {
        if (!ev.target.closest("g.node")) onGroup(back.get(el.id), ev);
      }));
      if (onEdge) svg.querySelectorAll("g.edge").forEach(el => el.addEventListener("click", ev => onEdge(back.get(el.id), ev)));
      this.apply();
      if (anchor != null && before.has(anchor)) this.keepInPlace(anchor, before.get(anchor));
      this.animate(before, anchor);
    }

    /** Screen centres of the drawn nodes and groups, by model id. */
    positions() {
      const out = new Map();
      this.svg?.querySelectorAll("g.node, g.cluster").forEach(el => {
        const r = el.getBoundingClientRect();
        out.set(this.back.get(el.id), { x: r.left + r.width / 2, y: r.top + r.height / 2 });
      });
      return out;
    }

    /** Scrolls so the element for `id` is centred where it was (`old`). */
    keepInPlace(id, old) {
      const now = this.positions().get(id);
      if (!now) return;
      this.element.scrollLeft += now.x - old.x;
      this.element.scrollTop += now.y - old.y;
    }

    /** Glides nodes and groups from their old screen positions; fades edges in. */
    animate(before, anchor) {
      if (!before.size || matchMedia("(prefers-reduced-motion: reduce)").matches) return;
      const after = this.positions();
      const origin = before.get(anchor);
      // Screen pixels per drawing unit (Graphviz draws in points; the view may be zoomed).
      const unit = this.svg.getBoundingClientRect().width / (this.svg.viewBox.baseVal?.width || this.size.w);
      const moving = [];
      this.svg.querySelectorAll("g.node, g.cluster").forEach(el => {
        const id = this.back.get(el.id);
        const from = before.get(id) ?? origin, to = after.get(id);
        if (!from || !to) return;
        const dx = (from.x - to.x) / unit, dy = (from.y - to.y) / unit;
        if (Math.abs(dx) + Math.abs(dy) < 1) return;
        el.style.transform = `translate(${dx}px, ${dy}px)`;
        if (!before.has(id)) el.style.opacity = "0";
        moving.push(el);
      });
      const edges = [...this.svg.querySelectorAll("g.edge")];
      edges.forEach(el => { el.style.opacity = "0"; });
      this.svg.getBoundingClientRect();   // apply the starting positions before transitioning
      for (const el of moving) {
        el.style.transition = "transform 280ms ease-out, opacity 280ms ease-out";
        el.style.transform = "";
        el.style.opacity = "";
      }
      edges.forEach(el => { el.style.transition = "opacity 200ms ease-in 180ms"; el.style.opacity = ""; });
    }

    zoom(factor) { this.scale *= factor; this.apply(); }

    fit() {
      if (!this.size) return;
      this.scale = Math.min(1, (this.element.clientWidth - 24) / this.size.w);
      this.apply();
    }

    apply() {
      if (!this.svg) return;
      this.svg.style.transform = `scale(${this.scale})`;
      this.canvas.style.width = this.size.w * this.scale + 24 + "px";
      this.canvas.style.height = this.size.h * this.scale + 24 + "px";
    }

    /** Scrolls the selected node into view, if any. */
    reveal() { this.svg?.querySelector("g.node.selected")?.scrollIntoView({ block: "center", inline: "center" }); }
  }

  ns.GraphView = GraphView;
})(globalThis.SilGraph ??= {});
