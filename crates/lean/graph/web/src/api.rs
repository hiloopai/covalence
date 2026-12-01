//! The JSON API over an opened [`Session`]. Every handler takes the query
//! parameters and returns JSON (or an error message, sent as HTTP 400).
//! Declarations are named by key: the name, or `name@Module` for one of
//! several declarations of a name.

use lean_graph_model::{
    DeclId, EdgeKind, Graph,
    filter::{self, Filter, under},
    trust::Patterns,
    view::{self, ConeMode, Cut, Fold, View},
};
use lean_graph_session::Session;
use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use std::sync::Mutex;

#[doc = "The params representation."]
pub type Params = FxHashMap<String, String>;

fn q<'a>(params: &'a Params, k: &str) -> Option<&'a str> {
    params.get(k).map(String::as_str)
}

fn list(params: &Params, k: &str) -> Vec<String> {
    q(params, k)
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn e<E: std::fmt::Display>(x: E) -> String {
    x.to_string()
}

/// Keeps a precomputed set of declarations.
struct Mask(Vec<bool>);

impl Filter for Mask {
    fn name(&self) -> String {
        "mask".into()
    }
    fn keep_node(&self, _g: &Graph, d: DeclId) -> bool {
        self.0[d as usize]
    }
}

#[doc = "The state representation."]
pub struct State {
    #[doc = "The sess recorded for this value."]
    pub sess: Session,
    /// Database declaration id → graph declaration.
    decl_of: FxHashMap<i64, DeclId>,
    community: Mutex<Option<Vec<Option<u32>>>>,
}

impl State {
    #[doc = "Construct an instance from the supplied inputs."]
    pub fn new(sess: Session) -> State {
        State {
            decl_of: sess.ids.decl_of(),
            sess,
            community: Mutex::new(None),
        }
    }

    fn g(&self) -> &Graph {
        &self.sess.graph
    }

    fn key(&self, d: DeclId) -> String {
        self.g().key(d).into_owned()
    }

    fn decl(&self, p: &Params) -> Result<DeclId, String> {
        let name = q(p, "name").ok_or("missing name")?;
        self.sess.decl(name)
    }

    #[doc = "Return or compute summary from the supplied inputs."]
    pub fn summary(&self) -> Result<Value, String> {
        let db = self.sess.db.lock().unwrap();
        let mut st = db
            .conn
            .prepare("SELECT DISTINCT scope || ':' || analysis || '.' || metric FROM analysis_decl")
            .map_err(e)?;
        let mut metrics: Vec<String> = st
            .query_map([], |r| r.get(0))
            .map_err(e)?
            .filter_map(Result::ok)
            .collect();
        let rank = |m: &str| {
            let m = m.split_once(':').map_or(m, |x| x.1);
            [
                "pagerank.pagerank",
                "degree.in_degree",
                "betweenness.betweenness",
                "kcore.core",
                "chains.height",
                "blowup.tree_per_byte",
            ]
            .iter()
            .position(|x| *x == m)
            .unwrap_or(9)
        };
        metrics.sort_by_key(|m| (rank(m), m.clone()));
        let g = self.g();
        let mut packages: Vec<&str> = g
            .modules
            .iter()
            .filter_map(|m| m.package.as_deref())
            .collect();
        packages.sort();
        packages.dedup();
        let meta: serde_json::Map<String, Value> = db
            .all_meta()
            .map_err(e)?
            .into_iter()
            .filter(|(k, _)| {
                ["project", "commit", "toolchain", "lean_versions", "source"].contains(&k.as_str())
            })
            .map(|(k, v)| (k, json!(v)))
            .collect();
        Ok(json!({
            "title": meta.get("project").and_then(Value::as_str).map_or("lean-graph".to_owned(), |p| format!("lean-graph: {p}")),
            "meta": meta,
            "decls": g.decls.iter().filter(|d| d.module.is_some()).count(),
            "modules": g.modules.iter().filter(|m| m.scanned).count(),
            "edges": g.edges.len(),
            "packages": packages,
            "decl_metrics": metrics,
        }))
    }

    #[doc = "Return or compute search from the supplied inputs."]
    pub fn search(&self, p: &Params) -> Value {
        let g = self.g();
        let needle = q(p, "q").unwrap_or("").to_lowercase();
        let limit: usize = q(p, "limit").and_then(|s| s.parse().ok()).unwrap_or(30);
        let mut hits: Vec<(usize, DeclId)> = Vec::new();
        for (i, d) in g.decls.iter().enumerate() {
            if d.module.is_none() || d.aux.is_some() {
                continue;
            }
            let lower = d.name.to_lowercase();
            if let Some(pos) = lower.find(&needle) {
                // Prefer exact, then suffix matches, then short names.
                let score = if lower == needle {
                    0
                } else if lower.ends_with(&needle) {
                    1
                } else {
                    2 + pos.min(1)
                };
                hits.push((score * 10_000 + d.name.len(), i as DeclId));
            }
        }
        hits.sort();
        Value::Array(
            hits.iter()
                .take(limit)
                .map(|&(_, i)| json!({ "name": self.key(i), "kind": g.decls[i as usize].kind.as_str(), "module": g.module_name(i) }))
                .collect(),
        )
    }

    #[doc = "Return or compute decl info from the supplied inputs."]
    pub fn decl_info(&self, p: &Params) -> Result<Value, String> {
        let g = self.g();
        let id = self.decl(p)?;
        let d = &g.decls[id as usize];
        let mut type_uses = Vec::new();
        let mut value_uses = Vec::new();
        for (t, k) in self.sess.out.edges(id) {
            match k {
                EdgeKind::Type => type_uses.push(self.key(t)),
                EdgeKind::Value => value_uses.push(self.key(t)),
                _ => {}
            }
        }
        let me = self.key(id);
        let mut users: Vec<String> = self
            .sess
            .inn
            .edges(id)
            .filter(|(_, k)| k.is_use())
            .map(|(s, _)| self.key(lean_graph_model::aux::root(g, s)))
            .collect();
        users.sort();
        users.dedup();
        users.retain(|u| *u != me);
        let mut scores = serde_json::Map::new();
        if let Some(db_id) = self.sess.ids.decls[id as usize] {
            let db = self.sess.db.lock().unwrap();
            let mut st = db
                .conn
                .prepare("SELECT scope || ':' || analysis || '.' || metric, value FROM analysis_decl WHERE decl = ?1")
                .map_err(e)?;
            let rows = st
                .query_map([db_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
                })
                .map_err(e)?;
            for r in rows.flatten() {
                scores.insert(r.0, json!(r.1));
            }
        }
        let homonyms: Vec<String> = g
            .decls_named(&d.name)
            .into_iter()
            .filter(|&x| x != id)
            .map(|x| self.key(x))
            .collect();
        Ok(json!({
            "name": me, "lean_name": d.name, "kind": d.kind.as_str(), "subkind": d.subkind(),
            "module": g.module_name(id), "flags": lean_graph_model::flag::names(d.flags),
            "aux": d.aux.map(|a| a.as_str()), "parent": d.parent.map(|p| self.key(p)),
            "lines": d.lines, "src_bytes": d.src_bytes,
            "type_size": d.type_size, "value_size": d.value_size, "sizes": d.sizes,
            "homonyms": homonyms,
            "scores": scores, "type_uses": type_uses, "value_uses": value_uses, "users": users,
        }))
    }

    #[doc = "Return or compute cone from the supplied inputs."]
    pub fn cone(&self, p: &Params) -> Result<Value, String> {
        let g = self.g();
        let id = self.decl(p)?;
        let mode = if q(p, "mode") == Some("proof") {
            ConeMode::Proof
        } else {
            ConeMode::Statement
        };
        let reverse = q(p, "reverse") == Some("1");
        let core = q(p, "core") == Some("1");
        let fold = if q(p, "fold") == Some("none") {
            Fold::None
        } else {
            Fold::Aux
        };
        let max: usize = q(p, "max")
            .and_then(|s| s.parse().ok())
            .unwrap_or(120)
            .min(2000);
        let kinds: Vec<EdgeKind> = q(p, "kinds")
            .unwrap_or("type,value,ctor,induct")
            .split(',')
            .filter_map(EdgeKind::parse)
            .collect();
        let subjects: Vec<DeclId> = list(p, "subjects")
            .iter()
            .filter_map(|n| g.decl(n))
            .collect();
        let trust = Patterns::parse(&list(p, "trust"));
        let trusted = trust.mask(g);
        let mask = if reverse {
            view::reverse_cone(g, &self.sess.inn, &[id])
        } else {
            let cut = Cut::new(g, &subjects, trusted.clone());
            view::cone_with(g, &self.sess.out, &[id], mode, &cut)
        };
        let mut filters: Vec<Box<dyn Filter>> = vec![Box::new(Mask(mask))];
        if !core {
            filters.push(Box::new(filter::Modules {
                include: Vec::new(),
                exclude: filter::CORE_MODULES.iter().map(|s| s.to_string()).collect(),
                drop_external: true,
            }));
        }
        let sel = filter::Selection::new(g, filters, fold, view::mask(&kinds));
        let v = sel.view(g);
        let mut by_module: FxHashMap<&str, usize> = FxHashMap::default();
        let mut frontier = 0;
        for i in 0..v.len() as u32 {
            *by_module
                .entry(g.module_name(v.nodes[i as usize]))
                .or_default() += 1;
            frontier += trusted
                .get(v.nodes[i as usize] as usize)
                .copied()
                .unwrap_or(false) as usize;
        }
        let mut by_module: Vec<(&str, usize)> = by_module.into_iter().collect();
        by_module.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        // The `max` nodes nearest the root, breadth first.
        let root = v.local_of(lean_graph_model::aux::root(g, id));
        let mut chosen = vec![false; v.len()];
        let mut order = Vec::new();
        if let Some(r) = root {
            let mut queue = std::collections::VecDeque::from([r]);
            chosen[r as usize] = true;
            while let Some(x) = queue.pop_front() {
                order.push(x);
                if order.len() >= max {
                    break;
                }
                let next: &[u32] = if reverse { v.pred(x) } else { v.succ(x) };
                for &t in next {
                    if !chosen[t as usize] && order.len() + queue.len() < max {
                        chosen[t as usize] = true;
                        queue.push_back(t);
                    }
                }
            }
        }
        Ok(json!({
            "count": v.len(),
            "frontier": frontier,
            "by_module": by_module,
            "model": model_of(&v, &chosen, root, &self.key(id), &trusted),
        }))
    }

    #[doc = "Return or compute top from the supplied inputs."]
    pub fn top(&self, p: &Params) -> Result<Value, String> {
        let g = self.g();
        let metric = q(p, "metric").unwrap_or("default:pagerank.pagerank");
        let (scope, metric) = metric.split_once(':').unwrap_or(("default", metric));
        let (a, m) = metric
            .split_once('.')
            .ok_or("metric must be [scope:]analysis.metric")?;
        let n: i64 = q(p, "n").and_then(|s| s.parse().ok()).unwrap_or(50);
        let kind = q(p, "kind").unwrap_or("");
        let db = self.sess.db.lock().unwrap();
        let mut st = db
            .conn
            .prepare(
                "SELECT a.decl, a.value FROM analysis_decl a JOIN decls d ON d.id = a.decl
                 WHERE a.scope = ?5 AND a.analysis = ?1 AND a.metric = ?2 AND (?3 = '' OR d.kind = ?3)
                 ORDER BY a.value DESC LIMIT ?4",
            )
            .map_err(e)?;
        let rows = st
            .query_map(rusqlite::params![a, m, kind, n, scope], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
            })
            .map_err(e)?;
        Ok(Value::Array(
            rows.filter_map(Result::ok)
                .filter_map(|(id, value)| {
                    let d = *self.decl_of.get(&id)?;
                    Some(json!({ "name": self.key(d), "kind": g.decls[d as usize].kind.as_str(), "module": g.module_name(d), "value": value }))
                })
                .collect(),
        ))
    }

    #[doc = "Return or compute metrics from the supplied inputs."]
    pub fn metrics(&self) -> Result<Value, String> {
        let db = self.sess.db.lock().unwrap();
        let mut st = db
            .conn
            .prepare(
                "SELECT scope || ':' || metric, value FROM analysis_results r
                 WHERE run = (SELECT max(run) FROM analysis_results r2 WHERE r2.metric = r.metric AND r2.scope = r.scope)
                 ORDER BY scope, metric",
            )
            .map_err(e)?;
        let rows = st
            .query_map([], |r| {
                Ok(json!({ "metric": r.get::<_, String>(0)?, "value": r.get::<_, f64>(1)? }))
            })
            .map_err(e)?;
        Ok(Value::Array(rows.filter_map(Result::ok).collect()))
    }

    fn communities(&self) -> Vec<Option<u32>> {
        let mut c = self.community.lock().unwrap();
        if let Some(v) = &*c {
            return v.clone();
        }
        let mut out = vec![None; self.g().decls.len()];
        let db = self.sess.db.lock().unwrap();
        if let Ok(mut st) = db.conn.prepare(
            "SELECT decl, value FROM analysis_decl
             WHERE analysis = 'communities' AND metric = 'community' ORDER BY scope = 'default'",
        ) && let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))
        {
            for (id, v) in rows.flatten() {
                if let Some(&d) = self.decl_of.get(&id) {
                    out[d as usize] = Some(v as u32);
                }
            }
        }
        *c = Some(out.clone());
        out
    }

    #[doc = "Modules in dense index order."]
    pub fn modules(&self, p: &Params) -> Value {
        let g = self.g();
        let prefix = q(p, "prefix").unwrap_or("");
        let depth: usize = q(p, "depth").and_then(|s| s.parse().ok()).unwrap_or(2);
        let comm = self.communities();
        let group_of = |m: &str| -> Option<String> {
            if !under(m, prefix) {
                return None;
            }
            let base = if prefix.is_empty() {
                0
            } else {
                prefix.matches('.').count() + 1
            };
            Some(lean_graph_model::prefix(m, base + depth).to_owned())
        };
        let mut groups: FxHashMap<String, (usize, FxHashMap<u32, usize>)> = FxHashMap::default();
        let gid: Vec<Option<String>> = g
            .modules
            .iter()
            .map(|m| if m.scanned { group_of(&m.name) } else { None })
            .collect();
        for (i, d) in g.decls.iter().enumerate() {
            let Some(m) = d.module else { continue };
            let Some(k) = &gid[m as usize] else { continue };
            let e = groups.entry(k.clone()).or_default();
            e.0 += 1;
            if let Some(c) = comm[i] {
                *e.1.entry(c).or_default() += 1;
            }
        }
        let mut edges: FxHashMap<(String, String), u64> = FxHashMap::default();
        for &(s, t, _) in &g.imports {
            if let (Some(a), Some(b)) = (&gid[s as usize], &gid[t as usize])
                && a != b
            {
                *edges.entry((a.clone(), b.clone())).or_default() += 1;
            }
        }
        let mut rows: Vec<(String, usize, Option<u32>)> = groups
            .iter()
            .map(|(k, (n, cs))| {
                (
                    k.clone(),
                    *n,
                    cs.iter()
                        .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
                        .map(|x| *x.0),
                )
            })
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        rows.truncate(400);
        let shown: rustc_hash::FxHashSet<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        let nodes: Vec<Value> = rows
            .iter()
            .map(|(k, n, c)| {
                let short = k.strip_prefix(prefix).unwrap_or(k).trim_start_matches('.');
                json!({ "id": k, "label": format!("{}\n{n} decls", if short.is_empty() { k.as_str() } else { short }),
                        "class": c.map(|c| format!("c{}", c % 10)).unwrap_or_default() })
            })
            .collect();
        let edges: Vec<Value> = edges
            .iter()
            .filter(|((a, b), _)| shown.contains(a.as_str()) && shown.contains(b.as_str()))
            .map(|((a, b), w)| json!({ "from": a, "to": b, "weight": w }))
            .collect();
        json!({
            "model": { "schema": "sil.graph.v1", "title": format!("modules under {prefix}"), "groups": [], "nodes": nodes, "edges": edges },
            "rows": rows.iter().map(|(k, n, c)| json!({ "name": k, "decls": n, "community": c })).collect::<Vec<_>>(),
        })
    }
}

/// A `sil.graph.v1` model of the chosen view nodes, grouped by module.
/// Node classes: the kind, `root`, and `trusted` for the frontier.
fn model_of(v: &View, chosen: &[bool], root: Option<u32>, title: &str, trusted: &[bool]) -> Value {
    let g = v.graph;
    let key = |i: u32| g.key(v.nodes[i as usize]).into_owned();
    let mut groups = std::collections::BTreeSet::new();
    let mut nodes = Vec::new();
    for i in 0..v.len() as u32 {
        if !chosen[i as usize] {
            continue;
        }
        let d = v.decl(i);
        let m = g.module_name(v.nodes[i as usize]).to_owned();
        let short = lean_graph_model::user_name(&d.name);
        let short = short.rsplit('.').next().unwrap_or(short);
        let mut class = d.kind.as_str().to_owned();
        if Some(i) == root {
            class.push_str(" root");
        }
        if trusted
            .get(v.nodes[i as usize] as usize)
            .copied()
            .unwrap_or(false)
        {
            class.push_str(" trusted");
        }
        let mut o = json!({ "id": key(i), "label": short, "class": class });
        if !m.is_empty() {
            o["parent"] = json!(m);
            groups.insert(m);
        }
        nodes.push(o);
    }
    let mut edges = Vec::new();
    for s in 0..v.len() as u32 {
        if !chosen[s as usize] {
            continue;
        }
        for (t, k) in v.succ_kinds(s) {
            if chosen[t as usize] {
                let class = if k & (1 << EdgeKind::Type as u8) != 0 {
                    "type"
                } else {
                    "value"
                };
                edges.push(json!({ "from": key(s), "to": key(t), "class": class }));
            }
        }
    }
    json!({
        "schema": "sil.graph.v1", "title": title,
        "groups": groups.into_iter().map(|m| json!({ "id": m, "label": m })).collect::<Vec<_>>(),
        "nodes": nodes, "edges": edges,
    })
}
