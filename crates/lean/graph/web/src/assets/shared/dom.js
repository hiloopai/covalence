// Small DOM helpers shared by the pages.
"use strict";
(function (ns) {
  /** `h("a", {href, onclick}, "text", child…)`: an element without HTML strings. */
  function h(tag, attrs = {}, ...children) {
    const el = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs)) {
      if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
      else if (v != null && v !== false) el.setAttribute(k, v === true ? "" : v);
    }
    el.append(...children.flat().filter(c => c != null));
    return el;
  }

  /** The page's JSON data block, checked against the expected schema. */
  function pageData(schema) {
    const data = JSON.parse(document.getElementById("data").textContent);
    if (schema && data.schema !== schema) console.warn(`expected ${schema}, got ${data.schema}`);
    return data;
  }

  /** Wires `[data-zoom=in|out|fit]` buttons inside `toolbar` to `view`. */
  function bindZoom(toolbar, view) {
    toolbar.querySelectorAll("[data-zoom]").forEach(b => b.addEventListener("click", () => {
      const z = b.dataset.zoom;
      if (z === "fit") view.fit(); else view.zoom(z === "in" ? 1.25 : 0.8);
    }));
  }

  Object.assign(ns, { h, pageData, bindZoom });
})(typeof module === "object" ? module.exports : (globalThis.SilGraph ??= {}));
