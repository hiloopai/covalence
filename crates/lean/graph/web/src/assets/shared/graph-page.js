// A page showing one graph model (sil.graph.v1, the data block) with zoom.
"use strict";
(async () => {
  const { pageData, bindZoom, GraphView } = SilGraph;
  const model = pageData("sil.graph.v1");
  document.getElementById("title").textContent = model.title;
  const bad = model.edges.filter(e => (e.class || "").includes("violation")).length;
  document.getElementById("summary").textContent =
    `${model.nodes.length} nodes · ${model.edges.length} edges` + (bad ? ` · ${bad} against declared dependencies (red)` : "") + " · sil graph";
  try {
    const view = await GraphView.create(document.getElementById("view"));
    view.show(model);
    view.fit();
    bindZoom(document.querySelector(".toolbar"), view);
  } catch (e) {
    document.getElementById("view").textContent = "Could not load the layout engine (needs network access to cdn.jsdelivr.net): " + e;
  }
})();
