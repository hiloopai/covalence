//! Writers for a [`View`]: JSON (`lean-graph.subgraph.v1`), GraphML, CSV
//! with Neo4j import headers (Makwana's format), and `sil.graph.v1` (the
//! drawable-graph contract of `sil graph`, `tools/sil/src/graph/README.md`).

use crate::{EdgeKind, view::View};
use serde_json::{Value, json};
use std::fmt::Write as _;

#[doc = "The subgraph schema tag or flag."]
pub const SUBGRAPH_SCHEMA: &str = "lean-graph.subgraph.v1";

/// Edge-kind names of a kind mask.
pub fn kind_names(m: u8) -> Vec<&'static str> {
    EdgeKind::ALL
        .iter()
        .filter(|k| m & (1 << **k as u8) != 0)
        .map(|k| k.as_str())
        .collect()
}

/// The attributes of a view node, shared by the JSON, node-link and GraphML
/// writers: `name` (the Lean name), `kind`, `subkind`, `module`, `package`,
/// `aux`, `members` (declarations folded into it), DAG sizes
/// (`type_size`, `value_size`), tree sizes (`type_tree`, `value_tree`),
/// depths, constant counts, `lines` (count) and `src_bytes`. Absent values
/// are omitted.
pub fn node_attrs(v: &View, i: u32) -> serde_json::Map<String, Value> {
    let g = v.graph;
    let d = v.decl(i);
    let id = v.nodes[i as usize];
    let mut o = serde_json::Map::new();
    o.insert("name".into(), json!(d.name));
    o.insert("kind".into(), json!(d.kind.as_str()));
    if let Some(s) = d.subkind() {
        o.insert("subkind".into(), json!(s));
    }
    o.insert("module".into(), json!(g.module_name(id)));
    if let Some(p) = d
        .module
        .and_then(|m| g.modules[m as usize].package.as_deref())
    {
        o.insert("package".into(), json!(p));
    }
    if let Some(a) = d.aux {
        o.insert("aux".into(), json!(a.as_str()));
    }
    o.insert("members".into(), json!(v.members[i as usize]));
    o.insert("type_size".into(), json!(d.type_size));
    o.insert("value_size".into(), json!(d.value_size));
    o.insert(
        "type_tree".into(),
        json!(d.sizes.type_tree.min(i64::MAX as u64)),
    );
    o.insert(
        "value_tree".into(),
        json!(d.sizes.value_tree.min(i64::MAX as u64)),
    );
    o.insert("type_depth".into(), json!(d.sizes.type_depth));
    o.insert("value_depth".into(), json!(d.sizes.value_depth));
    o.insert("type_consts".into(), json!(d.sizes.type_consts));
    o.insert("value_consts".into(), json!(d.sizes.value_consts));
    if d.lines.is_some() {
        o.insert("lines".into(), json!(d.line_count()));
    }
    if let Some(b) = d.src_bytes {
        o.insert("src_bytes".into(), json!(b));
    }
    o
}

/// Every edge of a view: `(from, to, kinds, weight)`.
pub fn edges<'v>(v: &'v View<'_>) -> impl Iterator<Item = (u32, u32, u8, u32)> + 'v {
    (0..v.len() as u32).flat_map(move |s| {
        let (a, b) = (
            v.out_off[s as usize] as usize,
            v.out_off[s as usize + 1] as usize,
        );
        (a..b).map(move |p| (s, v.out[p], v.out_kinds[p], v.out_weight[p]))
    })
}

/// `lean-graph.subgraph.v1`:
/// `{schema, title, nodes: [{id, name, kind, …}], edges: [[from, to, [kinds], weight]]}`,
/// where `from`/`to` index `nodes`, `id` is the node's unique key
/// ([`crate::Graph::key`]) and the other node fields are [`node_attrs`].
pub fn json(v: &View, title: &str) -> Value {
    let nodes: Vec<Value> = (0..v.len() as u32)
        .map(|i| {
            let mut o = serde_json::Map::new();
            o.insert("id".into(), json!(v.graph.key(v.nodes[i as usize])));
            o.extend(node_attrs(v, i));
            Value::Object(o)
        })
        .collect();
    let edges: Vec<Value> = edges(v)
        .map(|(s, t, k, w)| json!([s, t, kind_names(k), w]))
        .collect();
    json!({ "schema": SUBGRAPH_SCHEMA, "title": title, "nodes": nodes, "edges": edges })
}

/// NetworkX's node-link format (`nx.node_link_data`, `edges="edges"`): a
/// directed graph whose node ids are the declaration keys, with
/// [`node_attrs`] on nodes and `kinds` (comma-separated), `kind` (the first
/// of type, value, ctor, …) and `weight` on edges. Load it with
/// `nx.node_link_graph(data, edges="edges")`.
pub fn node_link(v: &View, title: &str) -> Value {
    let g = v.graph;
    let key = |i: u32| g.key(v.nodes[i as usize]).into_owned();
    let nodes: Vec<Value> = (0..v.len() as u32)
        .map(|i| {
            let mut o = node_attrs(v, i);
            o.insert("id".into(), json!(key(i)));
            Value::Object(o)
        })
        .collect();
    let edges: Vec<Value> = edges(v)
        .map(|(s, t, k, w)| {
            let names = kind_names(k);
            json!({ "source": key(s), "target": key(t), "kinds": names.join(","), "kind": names[0], "weight": w })
        })
        .collect();
    json!({
        "directed": true,
        "multigraph": false,
        "graph": { "name": title, "schema": "lean-graph.node-link.v1" },
        "nodes": nodes,
        "edges": edges,
    })
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// GraphML: node ids are the declaration keys; node attributes are
/// [`node_attrs`] (strings and longs), edge attributes `kinds`, `kind` and
/// `weight`. `nx.read_graphml` reads it (checked by the Python tests).
pub fn graphml(v: &View) -> String {
    let g = v.graph;
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<graphml xmlns=\"http://graphml.graphdrawing.org/xmlns\">\n",
    );
    const NODE_KEYS: &[(&str, &str)] = &[
        ("name", "string"),
        ("kind", "string"),
        ("subkind", "string"),
        ("module", "string"),
        ("package", "string"),
        ("aux", "string"),
        ("members", "long"),
        ("type_size", "long"),
        ("value_size", "long"),
        ("type_tree", "long"),
        ("value_tree", "long"),
        ("type_depth", "long"),
        ("value_depth", "long"),
        ("type_consts", "long"),
        ("value_consts", "long"),
        ("lines", "long"),
        ("src_bytes", "long"),
    ];
    for (id, ty) in NODE_KEYS {
        let _ = writeln!(
            out,
            "  <key id=\"{id}\" for=\"node\" attr.name=\"{id}\" attr.type=\"{ty}\"/>"
        );
    }
    for (id, ty) in [("kinds", "string"), ("kind", "string"), ("weight", "long")] {
        let _ = writeln!(
            out,
            "  <key id=\"e_{id}\" for=\"edge\" attr.name=\"{id}\" attr.type=\"{ty}\"/>"
        );
    }
    out.push_str("  <graph edgedefault=\"directed\">\n");
    let key = |i: u32| xml(&g.key(v.nodes[i as usize]));
    for i in 0..v.len() as u32 {
        let attrs = node_attrs(v, i);
        let _ = write!(out, "    <node id=\"{}\">", key(i));
        for (k, _) in NODE_KEYS {
            if let Some(x) = attrs.get(*k) {
                let text = match x {
                    Value::String(s) => xml(s),
                    x => x.to_string(),
                };
                let _ = write!(out, "<data key=\"{k}\">{text}</data>");
            }
        }
        out.push_str("</node>\n");
    }
    for (s, t, k, w) in edges(v) {
        let names = kind_names(k);
        let _ = writeln!(
            out,
            "    <edge source=\"{}\" target=\"{}\"><data key=\"e_kinds\">{}</data><data key=\"e_kind\">{}</data><data key=\"e_weight\">{w}</data></edge>",
            key(s),
            key(t),
            names.join(","),
            names[0]
        );
    }
    out.push_str("  </graph>\n</graphml>\n");
    out
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

/// Two CSV files with Neo4j `neo4j-admin import` headers, as in Makwana
/// (2017): nodes `objectId:ID,name,kind:LABEL,module`, edges
/// `:START_ID,:END_ID,weight:int,:TYPE`.
pub fn csv(v: &View) -> (String, String) {
    let g = v.graph;
    let mut nodes = String::from("objectId:ID,name,kind:LABEL,module,aux\n");
    for i in 0..v.len() as u32 {
        let d = v.decl(i);
        let _ = writeln!(
            nodes,
            "{i},{},{},{},{}",
            csv_field(&d.name),
            d.kind.as_str(),
            csv_field(g.module_name(v.nodes[i as usize])),
            d.aux.map_or("", |a| a.as_str())
        );
    }
    let mut edges = String::from(":START_ID,:END_ID,weight:int,:TYPE\n");
    for s in 0..v.len() as u32 {
        let (a, b) = (
            v.out_off[s as usize] as usize,
            v.out_off[s as usize + 1] as usize,
        );
        for p in a..b {
            let km = v.out_kinds[p];
            let ty = if km & (1 << EdgeKind::Type as u8) != 0 {
                "TYPE_USES"
            } else if km & (1 << EdgeKind::Value as u8) != 0 {
                "VALUE_USES"
            } else if km & (1 << EdgeKind::Ctor as u8) != 0 {
                "CONSTRUCTED_BY"
            } else {
                "USES"
            };
            let _ = writeln!(edges, "{s},{},{},{ty}", v.out[p], v.out_weight[p]);
        }
    }
    (nodes, edges)
}

/// `sil.graph.v1`: declarations as nodes inside their modules (groups),
/// edges classed `type` or `value`. For drawing small views (cones).
pub fn sil_graph(v: &View, title: &str) -> Value {
    let g = v.graph;
    let mut groups = std::collections::BTreeSet::new();
    let nodes: Vec<Value> = (0..v.len() as u32)
        .map(|i| {
            let d = v.decl(i);
            let m = g.module_name(v.nodes[i as usize]).to_owned();
            let short = crate::user_name(&d.name)
                .rsplit('.')
                .next()
                .unwrap_or(&d.name);
            let mut o = json!({ "id": g.key(v.nodes[i as usize]), "label": format!("{short}\n{}", d.kind.as_str()) });
            if !m.is_empty() {
                o["parent"] = json!(m);
                groups.insert(m);
            }
            if d.module.is_none() {
                o["class"] = json!("external");
            }
            o
        })
        .collect();
    let mut edges = Vec::new();
    for s in 0..v.len() as u32 {
        let (a, b) = (
            v.out_off[s as usize] as usize,
            v.out_off[s as usize + 1] as usize,
        );
        for p in a..b {
            let km = v.out_kinds[p];
            let class = if km & (1 << EdgeKind::Type as u8) != 0 {
                "type"
            } else {
                "value"
            };
            edges.push(json!({
                "from": g.key(v.nodes[s as usize]), "to": g.key(v.nodes[v.out[p] as usize]),
                "class": class
            }));
        }
    }
    let groups: Vec<Value> = groups
        .into_iter()
        .map(|m| json!({ "id": m, "label": m }))
        .collect();
    json!({ "schema": "sil.graph.v1", "title": title, "groups": groups, "nodes": nodes, "edges": edges })
}
