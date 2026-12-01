#![deny(missing_docs)]
//! The lean-graph viewer: a tiny HTTP server over an opened database, and
//! self-contained HTML pages.
//!
//! - [`pages`]: the pages reuse `sil graph`'s browser modules unchanged
//!   (theme, DOM helpers, DOT conversion and `GraphView`, which lays graphs
//!   out with Graphviz compiled to WebAssembly), embedded straight from
//!   `tools/sil/src/graph/assets`, and speak its `sil.graph.v1` contract.
//!   Only `app-core.js` (pure functions, tested in Node) and
//!   `app.js`/`app.html`/`app.css` are specific to declarations.
//! - [`api`]: the JSON API (all `GET`):
//!   - `/api/summary`: counts, packages, provenance, the stored per-declaration metrics;
//!   - `/api/search?q=&limit=`: declarations whose name contains `q`;
//!   - `/api/decl?name=`: details, sizes, stored scores, direct uses and users;
//!   - `/api/cone?name=&mode=statement|proof&reverse=0|1&fold=aux|none&core=0|1&kinds=type,value,…&subjects=a,b&trust=P,Q&max=`:
//!     the cone's size per module and a `sil.graph.v1` model of its `max`
//!     nodes nearest the root (trusted declarations are reached, not entered);
//!   - `/api/top?metric=[scope:]analysis.metric&n=&kind=`: the top declarations by a stored score;
//!   - `/api/modules?prefix=&depth=`: modules grouped by name prefix, coloured
//!     by their majority community, with import edges;
//!   - `/api/metrics`: the latest value of every stored metric.
//!
//! Scores written by any analysis, Rust or Python (`analysis_decl`), appear
//! under "Top" without changes here.

pub mod api;
pub mod pages;

pub use pages::{VIZ, static_page};

use api::{Params, State};
use lean_graph_session::Session;
use std::path::Path;

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                if let Ok(x) =
                    u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16)
                {
                    out.push(x);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(url: &str) -> (String, Params) {
    let (path, qs) = url.split_once('?').unwrap_or((url, ""));
    let params = qs
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (decode(k), decode(v))
        })
        .collect();
    (path.to_owned(), params)
}

/// Answers one request: `(body, is_json)` or an error message.
pub fn handle(st: &State, url: &str, assets: Option<&Path>) -> Result<(String, bool), String> {
    let (path, params) = parse_query(url);
    match path.as_str() {
        "/" | "/index.html" => pages::app_page(assets)
            .map(|s| (s, false))
            .map_err(|e| e.to_string()),
        "/api/summary" => st.summary().map(|v| (v.to_string(), true)),
        "/api/search" => Ok((st.search(&params).to_string(), true)),
        "/api/decl" => st.decl_info(&params).map(|v| (v.to_string(), true)),
        "/api/cone" => st.cone(&params).map(|v| (v.to_string(), true)),
        "/api/top" => st.top(&params).map(|v| (v.to_string(), true)),
        "/api/modules" => Ok((st.modules(&params).to_string(), true)),
        "/api/metrics" => st.metrics().map(|v| (v.to_string(), true)),
        _ => Err(format!("no route {path}")),
    }
}

/// Serves the viewer on `addr` until interrupted.
pub fn serve(sess: Session, addr: &str, assets: Option<&Path>) -> Result<(), String> {
    let st = State::new(sess);
    let server = tiny_http::Server::http(addr).map_err(|e| e.to_string())?;
    eprintln!("lean-graph viewer on http://{addr}/");
    let json_header = tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap();
    let html_header =
        tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
    let no_sniff = tiny_http::Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap();
    for req in server.incoming_requests() {
        let resp = match handle(&st, req.url(), assets) {
            Ok((body, is_json)) => tiny_http::Response::from_string(body).with_header(if is_json {
                json_header.clone()
            } else {
                html_header.clone()
            }),
            Err(e) => tiny_http::Response::from_string(e).with_status_code(400),
        };
        let _ = req.respond(resp.with_header(no_sniff.clone()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn query_strings_decode() {
        let (p, q) = parse_query("/api/decl?name=Foo.bar%E2%82%81&x=a+b");
        assert_eq!(p, "/api/decl");
        assert_eq!(q["name"], "Foo.bar₁");
        assert_eq!(q["x"], "a b");
    }

    #[test]
    fn pages_embed_every_asset() {
        assert!(pages::app_page(None).unwrap().contains("GraphView"));
        let html = static_page(
            "t",
            &json!({ "schema": "sil.graph.v1", "nodes": [], "edges": [] }),
        )
        .unwrap();
        assert!(html.contains("sil.graph.v1"));
    }
}
