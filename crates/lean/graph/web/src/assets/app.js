// lean-graph viewer, DOM part: search a declaration, draw its cone or
// reverse cone, browse top-N tables and a module map coloured by community.
// Talks to the JSON API of `lean-graph serve` (crates/lean-graph-web/src/api.rs),
// draws with sil graph's GraphView (Graphviz as WebAssembly), and keeps its
// pure logic in app-core.js.
"use strict";
(async () => {
  const { h, bindZoom, GraphView } = SilGraph;
  const { fmt, coneQuery, queryString, summaryLine, sizeLine, coneHeading } = LeanGraph;
  const $ = id => document.getElementById(id);
  const api = async (path, params = {}) => {
    const q = queryString(params);
    const r = await fetch(`/api/${path}${q ? "?" + q : ""}`);
    if (!r.ok) throw new Error(await r.text());
    return r.json();
  };
  const link = (name, label = name) => h("a", { onclick: () => select(name) }, label);

  let view = null;
  try {
    view = await GraphView.create($("view"), { onNode: id => select(id) });
    bindZoom(document.querySelector(".toolbar"), view);
  } catch (e) {
    $("view").textContent = "Could not load the layout engine (needs network access to cdn.jsdelivr.net): " + e;
  }
  const summary = await api("summary");
  $("summary").textContent = summaryLine(summary);
  document.title = summary.title;

  // Tabs.
  document.querySelectorAll("#side nav button").forEach(b => b.addEventListener("click", () => tab(b.dataset.tab)));
  function tab(name) {
    document.querySelectorAll("#side nav button").forEach(b => b.classList.toggle("on", b.dataset.tab === name));
    document.querySelectorAll("#side section").forEach(s => { s.hidden = s.id !== "tab-" + name; });
    if (name === "top" && !$("tab-top").childElementCount) showTop(summary.decl_metrics[0]);
    if (name === "modules" && !$("tab-modules").childElementCount) showModules("", 2);
    if (name === "metrics" && !$("tab-metrics").childElementCount) showMetrics();
  }

  // Search.
  let timer = null;
  $("q").addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(async () => {
      const q = $("q").value.trim();
      if (q.length < 2) return;
      const hits = await api("search", { q, limit: 30 });
      $("hits").replaceChildren(...hits.map(x => h("option", { value: x.name }, `${x.kind} · ${x.module}`)));
      if (hits.some(x => x.name === q)) select(q);
    }, 200);
  });
  $("q").addEventListener("keydown", e => { if (e.key === "Enter") select($("q").value.trim()); });
  for (const id of ["mode", "reverse", "fold", "core", "ktype", "kvalue", "max", "subjects", "trust"]) $(id).addEventListener("change", () => current && select(current));

  let current = null;
  const settings = () => ({ mode: $("mode").value, reverse: $("reverse").checked, fold: $("fold").checked,
    core: $("core").checked, type: $("ktype").checked, value: $("kvalue").checked, max: $("max").value,
    subjects: $("subjects").value, trust: $("trust").value });

  async function select(name) {
    current = name;
    $("q").value = name;
    tab("decl");
    let d;
    try { d = await api("decl", { name }); } catch (e) { $("tab-decl").replaceChildren(h("p", { class: "bad" }, String(e))); return; }
    const s = settings();
    const cone = await api("cone", coneQuery(name, s));
    const scores = Object.entries(d.scores).map(([k, v]) => h("tr", {}, h("td", {}, k), h("td", { class: "num" }, fmt(v))));
    const list = (title, xs) => xs.length ? [h("h3", {}, `${title} (${xs.length})`), h("ul", {}, xs.slice(0, 200).map(x => h("li", {}, link(x))))] : [];
    $("tab-decl").replaceChildren(
      h("h2", {}, d.name),
      h("div", {}, h("span", { class: "tag" }, d.kind), d.subkind ? h("span", { class: "tag" }, d.subkind) : null,
        d.aux ? h("span", { class: "tag" }, "aux: " + d.aux) : null, ...d.flags.map(f => h("span", { class: "tag" }, f))),
      h("p", { class: "muted" }, sizeLine(d)),
      d.parent ? h("p", {}, "helper of ", link(d.parent)) : null,
      d.homonyms && d.homonyms.length ? h("p", {}, "also defined as ", ...d.homonyms.map(x => link(x))) : null,
      h("h3", {}, coneHeading(cone, s)),
      h("table", {}, cone.by_module.slice(0, 15).map(([m, c]) => h("tr", {}, h("td", {}, m), h("td", { class: "num" }, c)))),
      scores.length ? h("h3", {}, "scores") : null, scores.length ? h("table", {}, scores) : null,
      ...list("type uses", d.type_uses), ...list("value uses", d.value_uses), ...list("used by", d.users),
    );
    if (view) {
      view.show(cone.model, { selected: name, anchor: name });
      view.fit();
    }
    $("summary").textContent = `${cone.count} in cone, drawing ${cone.model.nodes.length}`;
  }

  async function showTop(metric) {
    const kind = $("tab-top").querySelector("select.kind")?.value || "";
    const rows = await api("top", { metric, n: 100, kind });
    const pick = h("select", { onchange: e => showTop(e.target.value) },
      summary.decl_metrics.map(m => h("option", { value: m, selected: m === metric }, m)));
    const kinds = h("select", { class: "kind", onchange: () => showTop(pick.value) },
      ["", "theorem", "def", "inductive", "axiom", "opaque"].map(k => h("option", { value: k, selected: k === kind }, k || "any kind")));
    $("tab-top").replaceChildren(h("div", {}, pick, " ", kinds),
      h("table", {}, rows.map((r, i) => h("tr", {}, h("td", { class: "num" }, i + 1), h("td", {}, link(r.name), h("div", { class: "muted" }, `${r.kind} · ${r.module}`)), h("td", { class: "num" }, fmt(r.value))))));
  }

  async function showModules(prefix, depth) {
    const m = await api("modules", { prefix, depth });
    const input = h("input", { type: "search", value: prefix, placeholder: "module prefix", size: 24 });
    const dsel = h("select", {}, [1, 2, 3, 4, 5, 6].map(d => h("option", { value: d, selected: d === depth }, `depth ${d}`)));
    const go = h("button", { onclick: () => showModules(input.value.trim(), Number(dsel.value)) }, "show");
    $("tab-modules").replaceChildren(h("div", {}, input, " ", dsel, " ", go),
      h("p", { class: "muted" }, `${m.model.nodes.length} groups; colour = majority community (communities analysis)`),
      h("table", {}, m.rows.map(r => h("tr", {}, h("td", {}, h("a", { onclick: () => showModules(r.name, depth + 1) }, r.name)), h("td", { class: "num" }, r.decls), h("td", { class: "num" }, r.community ?? "")))));
    if (view) { view.show(m.model, {}); view.fit(); }
  }

  async function showMetrics() {
    const rows = await api("metrics");
    $("tab-metrics").replaceChildren(h("p", { class: "muted" }, "latest stored value of each metric (lean-graph analyze)"),
      h("table", {}, rows.map(r => h("tr", {}, h("td", {}, r.metric), h("td", { class: "num" }, fmt(r.value))))));
  }

  const start = new URLSearchParams(location.search).get("decl");
  if (start) select(start);
})();
