// lean-graph viewer, pure part: no DOM, no network. Formats numbers, turns
// the toolbar's settings into API queries, and summarises API answers. Runs
// in browsers (globalThis.LeanGraph) and in Node (module.exports), where
// tests/viewer.test.js checks it.
"use strict";
(function (ns) {
  /** A number for tables: integers and large values rounded, others to 3 digits. */
  const fmt = x => (Math.abs(x) >= 100 || Number.isInteger(x) ? String(Math.round(x * 100) / 100) : x.toPrecision(3));

  /** Comma-separated text to a clean list. */
  const csv = s => String(s || "").split(",").map(x => x.trim()).filter(Boolean);

  /**
   * `/api/cone` parameters for a declaration and the toolbar settings
   * `{mode, reverse, fold, core, type, value, max, subjects, trust}`.
   */
  function coneQuery(name, s) {
    const kinds = ["ctor", "induct", "extends"];
    if (s.type) kinds.push("type");
    if (s.value) kinds.push("value");
    return {
      name, mode: s.mode || "statement", reverse: s.reverse ? 1 : 0, fold: s.fold === false ? "none" : "aux",
      core: s.core ? 1 : 0, kinds: kinds.join(","), max: String(s.max || 120),
      subjects: csv(s.subjects).join(","), trust: csv(s.trust).join(","),
    };
  }

  /** A query string, as the server parses it. */
  const queryString = params => new URLSearchParams(params).toString();

  /** One line describing a database (`/api/summary`). */
  function summaryLine(sum) {
    const n = x => Number(x).toLocaleString("en");
    const where = sum.meta && sum.meta.project ? ` · ${sum.meta.project}${sum.meta.commit ? " @ " + sum.meta.commit.slice(0, 10) : ""}` : "";
    return `${n(sum.decls)} declarations · ${n(sum.modules)} modules · ${n(sum.edges)} edges${where}`;
  }

  /** One line of sizes for a declaration (`/api/decl`). */
  function sizeLine(d) {
    const parts = [d.module || "(external)"];
    if (d.lines) parts.push(`lines ${d.lines[0]}–${d.lines[1]}`);
    if (d.src_bytes != null) parts.push(`${d.src_bytes} source bytes`);
    const z = d.sizes || {};
    parts.push(`type ${d.type_size} nodes (tree ${z.type_tree ?? "?"}, depth ${z.type_depth ?? "?"})`);
    parts.push(`value ${d.value_size} (tree ${z.value_tree ?? "?"}, depth ${z.value_depth ?? "?"})`);
    return parts.join(" · ");
  }

  /** The heading of a cone (`/api/cone`). */
  function coneHeading(cone, s) {
    const what = `${s.reverse ? "reverse " : ""}${s.mode || "statement"} cone`;
    const cut = cone.frontier ? `, stopping at ${cone.frontier} trusted` : "";
    return `${what}: ${cone.count} declarations in ${cone.by_module.length} modules${cut}`;
  }

  Object.assign(ns, { fmt, csv, coneQuery, queryString, summaryLine, sizeLine, coneHeading });
})(typeof module === "object" ? module.exports : (globalThis.LeanGraph ??= {}));
