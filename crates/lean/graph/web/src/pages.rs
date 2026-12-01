//! The pages: `sil graph`'s browser modules (embedded from
//! `tools/sil/src/graph/assets`) plus the viewer's own `app.*` files, and
//! the page builder that inlines them.

use serde_json::Value;
use std::{borrow::Cow, path::Path};

/// Graphviz compiled to WebAssembly, as pinned by `sil graph` (`page.rs`).
pub const VIZ: &str = "https://cdn.jsdelivr.net/npm/@viz-js/viz@3.29.0/dist/viz-global.js";

/// Assets: sil graph's generic modules, then ours.
pub const EMBEDDED: &[(&str, &str)] = &[
    ("theme.css", include_str!("assets/shared/theme.css")),
    ("graph.css", include_str!("assets/shared/graph.css")),
    (
        "graph-page.html",
        include_str!("assets/shared/graph-page.html"),
    ),
    ("dot.js", include_str!("assets/shared/dot.js")),
    ("dom.js", include_str!("assets/shared/dom.js")),
    ("graph-view.js", include_str!("assets/shared/graph-view.js")),
    ("graph-page.js", include_str!("assets/shared/graph-page.js")),
    ("app.css", include_str!("assets/app.css")),
    ("app-core.js", include_str!("assets/app-core.js")),
    ("app.html", include_str!("assets/app.html")),
    ("app.js", include_str!("assets/app.js")),
];

/// Read a known viewer asset, preferring the configured override directory.
pub fn asset(dir: Option<&Path>, name: &str) -> std::io::Result<Cow<'static, str>> {
    let (_, embedded) = EMBEDDED.iter().find(|(n, _)| *n == name).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, format!("no asset {name}"))
    })?;
    if let Some(dir) = dir
        && let Ok(override_contents) = std::fs::read_to_string(dir.join(name))
    {
        return Ok(Cow::Owned(override_contents));
    }
    Ok(Cow::Borrowed(embedded))
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Assembles a page as `sil graph`'s page builder does: styles, body
/// markup, an optional JSON data block, the layout engine, scripts.
fn page(
    dir: Option<&Path>,
    title: &str,
    styles: &[&str],
    body: &str,
    data: Option<&Value>,
    scripts: &[&str],
) -> std::io::Result<String> {
    let mut out =
        String::from("<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    out.push_str(&format!("<title>{}</title>\n", escape(title)));
    for s in styles {
        out.push_str(&format!("<style>\n{}</style>\n", asset(dir, s)?));
    }
    out.push_str("</head>\n<body>\n");
    out.push_str(&asset(dir, body)?);
    if let Some(d) = data {
        out.push_str(&format!(
            "\n<script type=\"application/json\" id=\"data\">{}</script>\n",
            d.to_string().replace("</", "<\\/")
        ));
    }
    out.push_str(&format!(
        "<script src=\"{VIZ}\" crossorigin=\"anonymous\" integrity=\"sha384-39ZxW8vr+xPchaaptsOWpdQjpckcdy40zkLeHLA4Yv3x0el06s2iBnWQ/s/ppFXQ\"></script>\n"
    ));
    for s in scripts {
        out.push_str(&format!("<script>\n{}</script>\n", asset(dir, s)?));
    }
    out.push_str("</body>\n</html>\n");
    Ok(out)
}

/// A self-contained page drawing one `sil.graph.v1` model (sil graph's
/// static graph page, unchanged).
pub fn static_page(title: &str, model: &Value) -> std::io::Result<String> {
    page(
        None,
        title,
        &["theme.css", "graph.css"],
        "graph-page.html",
        Some(model),
        &["dot.js", "dom.js", "graph-view.js", "graph-page.js"],
    )
}

#[doc = "Return or compute app page from the supplied inputs."]
pub fn app_page(dir: Option<&Path>) -> std::io::Result<String> {
    page(
        dir,
        "lean-graph",
        &["theme.css", "graph.css", "app.css"],
        "app.html",
        None,
        &["dot.js", "dom.js", "graph-view.js", "app-core.js", "app.js"],
    )
}
