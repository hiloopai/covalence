// A tree over items given their paths, with summed measures, and the set of
// nodes visible when some nodes are open. Generic and pure.
"use strict";
(function (ns) {
  class Hierarchy {
    /**
     * @param items   any array
     * @param pathOf  (item, index) => string[]: the item's path from the root
     * @param measure (item) => {name: number}: summed up the tree into `node.totals`
     * @param tags    (item) => string[]: collected up the tree into `node.tags`
     */
    constructor(items, { pathOf, measure = () => ({}), tags = () => [], label = "" }) {
      this.root = Hierarchy.node("", label, null);
      this.byId = new Map([["", this.root]]);
      this.leafOf = [];
      items.forEach((item, i) => {
        let node = this.root;
        for (const part of pathOf(item, i)) node = this.child(node, part);
        if (node.children.size) node = this.child(node, "·");   // an item that is also a prefix
        if (node.item !== undefined) node = this.child(node, "#" + i);   // never lose an item to a clash
        node.item = i;
      });
      this.hoist(this.root);
      this.sum(this.root, items, measure, tags);
    }

    static node(id, name, parent) {
      return { id, name, parent, children: new Map(), item: undefined, totals: {}, tags: new Set() };
    }

    child(node, name) {
      if (!node.children.has(name)) {
        const c = Hierarchy.node(node.id + "/" + name, name, node);
        node.children.set(name, c);
        this.byId.set(c.id, c);
      }
      return node.children.get(name);
    }

    /** An item whose node later gained children moves into a `·` child. */
    hoist(node) {
      if (node.item !== undefined && node.children.size) {
        let c = this.child(node, "·");
        if (c.item !== undefined) c = this.child(node, "#" + node.item);
        c.item = node.item;
        node.item = undefined;
      }
      node.children.forEach(c => this.hoist(c));
    }

    sum(node, items, measure, tags) {
      node.totals = { count: 0 };
      if (node.item !== undefined) {
        const item = items[node.item];
        this.leafOf[node.item] = node;
        node.totals = { count: 1, ...measure(item) };
        for (const t of tags(item)) node.tags.add(t);
      }
      node.children.forEach(c => {
        this.sum(c, items, measure, tags);
        for (const [k, v] of Object.entries(c.totals)) node.totals[k] = (node.totals[k] || 0) + v;
        c.tags.forEach(t => node.tags.add(t));
      });
    }

    isLeaf(node) { return node.children.size === 0; }

    /** Nodes from the root (exclusive) down to `node` (inclusive). */
    pathTo(node) {
      const out = [];
      for (let n = node; n && n !== this.root; n = n.parent) out.unshift(n);
      return out;
    }

    /** The visible node standing for item `i`, given the set of open node ids. */
    shown(i, open) {
      let v = this.root;
      for (const n of this.pathTo(this.leafOf[i])) { if (!open.has(v.id)) break; v = n; }
      return v;
    }

    /** Visible nodes: children of open nodes that are not themselves open groups. */
    frontier(open) {
      const out = [];
      const walk = n => n.children.forEach(c => (open.has(c.id) && c.children.size ? walk(c) : out.push(c)));
      walk(this.root);
      return out;
    }

    /** Ids to open so that item `i` is visible. */
    revealing(i) { return this.pathTo(this.leafOf[i].parent).map(n => n.id).concat([""]); }
  }

  ns.Hierarchy = Hierarchy;
})(typeof module === "object" ? module.exports : (globalThis.SilGraph ??= {}));
