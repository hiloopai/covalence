//! `covalence`: the Rust half of the `covalence.lean_graph` Python package.
//!
//! PyO3 comes through covalence's facade (`covalence-lib-python`, the
//! stable ABI for Python 3.11 and later), as in covalence's own bindings.
//! The Python module (`python/covalence/lean_graph.py`) turns the columns
//! returned here into NumPy arrays, NetworkX graphs and dictionaries.
//!
//! Numeric columns cross as little-endian `bytes` with a dtype, so no
//! NumPy dependency is needed at build time; complex results cross as JSON.

use covalence_lib_python::pyo3;
use lean_graph_model::{
    DeclId, EdgeKind,
    filter::Config,
    output::Output,
    view::{ConeMode, View},
};
use lean_graph_session::{Session, load_config, load_profile};
use pyo3::{
    exceptions::PyKeyError,
    prelude::*,
    types::{PyBytes, PyDict, PyList, PyString},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use crate::fail;

#[derive(FromPyObject)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
enum FilterValue {
    Flag(bool),
    Text(String),
    Names(Vec<String>),
}

#[derive(FromPyObject)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
enum Overrides {
    Fields(BTreeMap<String, FilterValue>),
    Lines(Vec<String>),
}

/// An opened lean-graph database and its loaded graph.
#[pyclass(frozen, name = "LeanGraphDatabase", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyDatabase {
    sess: Arc<Session>,
    path: PathBuf,
}

/// A filtered, folded view: its nodes and edges, materialised.
#[pyclass(frozen, name = "LeanGraphView", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyView {
    sess: Arc<Session>,
    config: Config,
    nodes: Vec<DeclId>,
    local: Vec<u32>,
    out_off: Vec<u32>,
    out: Vec<u32>,
    out_kinds: Vec<u8>,
    out_weight: Vec<u32>,
    in_off: Vec<u32>,
    inn: Vec<u32>,
    members: Vec<u32>,
}

impl PyView {
    fn of(sess: &Arc<Session>, config: Config) -> PyView {
        let v = sess.view(&config);
        PyView {
            sess: sess.clone(),
            config,
            nodes: v.nodes,
            local: v.local,
            out_off: v.out_off,
            out: v.out,
            out_kinds: v.out_kinds,
            out_weight: v.out_weight,
            in_off: v.in_off,
            inn: v.inn,
            members: v.members,
        }
    }

    /// The view, borrowing the session's graph.
    fn view(&self) -> View<'_> {
        View {
            graph: &self.sess.graph,
            nodes: self.nodes.clone(),
            local: self.local.clone(),
            out_off: self.out_off.clone(),
            out: self.out.clone(),
            out_kinds: self.out_kinds.clone(),
            out_weight: self.out_weight.clone(),
            in_off: self.in_off.clone(),
            inn: self.inn.clone(),
            members: self.members.clone(),
        }
    }
}

fn le_bytes<T: Copy, const N: usize>(xs: &[T], f: impl Fn(T) -> [u8; N]) -> Vec<u8> {
    let mut out = Vec::with_capacity(xs.len() * N);
    for &x in xs {
        out.extend_from_slice(&f(x));
    }
    out
}

/// An analysis output as JSON, with declarations and modules by key/name.
fn output_json(sess: &Session, o: &Output) -> Value {
    let g = &sess.graph;
    let decl_scores: serde_json::Map<String, Value> = o
        .decl_scores
        .iter()
        .map(|(m, rows)| {
            let r: serde_json::Map<String, Value> = rows
                .iter()
                .map(|(d, v)| (g.key(*d).into_owned(), json!(v)))
                .collect();
            (m.clone(), Value::Object(r))
        })
        .collect();
    let module_scores: serde_json::Map<String, Value> = o
        .module_scores
        .iter()
        .map(|(m, rows)| {
            let r: serde_json::Map<String, Value> = rows
                .iter()
                .map(|(x, v)| (g.modules[*x as usize].name.clone(), json!(v)))
                .collect();
            (m.clone(), Value::Object(r))
        })
        .collect();
    json!({
        "metrics": o.metrics.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
        "decl_scores": decl_scores,
        "module_scores": module_scores,
        "groups": o.groups,
        "notes": o.notes,
    })
}

/// The reverse of [`output_json`]: unknown keys are errors.
fn output_from_json(sess: &Session, analysis: &str, v: &Value) -> PyResult<Output> {
    let g = &sess.graph;
    let mut o = Output::default();
    let obj = |k: &str| v.get(k).and_then(Value::as_object);
    for (k, x) in obj("metrics").into_iter().flatten() {
        let name = if k.starts_with(&format!("{analysis}.")) {
            k.clone()
        } else {
            format!("{analysis}.{k}")
        };
        o.metrics.push((
            name,
            x.as_f64()
                .ok_or_else(|| fail(format!("metric {k}: not a number")))?,
        ));
    }
    for (m, rows) in obj("decl_scores").into_iter().flatten() {
        let mut out = Vec::new();
        for (key, x) in rows.as_object().into_iter().flatten() {
            let d = g
                .decl(key)
                .ok_or_else(|| PyKeyError::new_err(format!("no declaration {key}")))?;
            out.push((d, x.as_f64().unwrap_or(f64::NAN)));
        }
        o.decl_scores.push((m.clone(), out));
    }
    for (m, rows) in obj("module_scores").into_iter().flatten() {
        let mut out = Vec::new();
        for (name, x) in rows.as_object().into_iter().flatten() {
            let id = g
                .module(name)
                .ok_or_else(|| PyKeyError::new_err(format!("no module {name}")))?;
            out.push((id, x.as_f64().unwrap_or(f64::NAN)));
        }
        o.module_scores.push((m.clone(), out));
    }
    for gr in v
        .get("groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let a = gr
            .as_array()
            .ok_or_else(|| fail("groups: expected [kind, group, member, value]"))?;
        let s = |i: usize| a.get(i).and_then(Value::as_str).unwrap_or("").to_owned();
        o.groups.push((
            s(0),
            s(1),
            s(2),
            a.get(3).and_then(Value::as_f64).unwrap_or(1.0),
        ));
    }
    Ok(o)
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyDatabase {
    /// Opens a database written by `lean-graph extract` and loads its graph.
    #[new]
    fn new(py: Python<'_>, path: PathBuf) -> PyResult<Self> {
        let sess = py.detach(|| Session::open(&path)).map_err(fail)?;
        Ok(PyDatabase {
            sess: Arc::new(sess),
            path,
        })
    }

    /// The path of the opened graph database.
    #[getter]
    fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// Provenance: project, commit, toolchain, … (the `meta` table).
    fn meta(&self) -> PyResult<Vec<(String, String)>> {
        self.sess.db.lock().unwrap().all_meta().map_err(fail)
    }

    /// Counts: declarations (scanned), all nodes, edges, modules.
    fn counts(&self) -> (usize, usize, usize, usize) {
        let g = &self.sess.graph;
        (
            g.decls.iter().filter(|d| d.module.is_some()).count(),
            g.decls.len(),
            g.edges.len(),
            g.modules.iter().filter(|m| m.scanned).count(),
        )
    }

    /// Apply a filter file, TOML text and overrides in that order.
    ///
    /// Pass a dictionary of filter fields or a list of `KEY=VALUE` lines.
    #[pyo3(signature = (toml = None, file = None, set = Overrides::Lines(Vec::new())))]
    fn view(
        &self,
        py: Python<'_>,
        toml: Option<String>,
        file: Option<PathBuf>,
        set: Overrides,
    ) -> PyResult<PyView> {
        let mut lines: Vec<String> = toml.into_iter().collect();
        match set {
            Overrides::Lines(set) => lines.extend(set),
            Overrides::Fields(fields) if fields.is_empty() => {}
            Overrides::Fields(fields) => {
                let fields: toml::Table = fields
                    .into_iter()
                    .map(|(key, value)| {
                        let value = match value {
                            FilterValue::Flag(v) => toml::Value::Boolean(v),
                            FilterValue::Text(v) => toml::Value::String(v),
                            FilterValue::Names(v) => v.into(),
                        };
                        (key, value)
                    })
                    .collect();
                lines.push(toml::to_string(&fields).map_err(fail)?);
            }
        }
        let config = load_config(file.as_deref(), &lines).map_err(fail)?;
        let sess = self.sess.clone();
        Ok(py.detach(|| PyView::of(&sess, config)))
    }

    /// Runs analyses on a view; returns JSON `{analysis: {metrics,
    /// decl_scores, module_scores, groups, notes}}`.
    #[pyo3(signature = (view, analyses = Vec::new(), roots = Vec::new(), params = None, trust = Vec::new(), trust_profile = None, top = 15))]
    #[allow(clippy::too_many_arguments)]
    fn analyze(
        &self,
        py: Python<'_>,
        view: &PyView,
        analyses: Vec<String>,
        roots: Vec<String>,
        params: Option<String>,
        trust: Vec<String>,
        trust_profile: Option<PathBuf>,
        top: usize,
    ) -> PyResult<String> {
        let params: serde_json::Map<String, Value> = match params {
            Some(p) => serde_json::from_str(&p).map_err(fail)?,
            None => Default::default(),
        };
        let profile = load_profile(trust_profile.as_deref(), &trust).map_err(fail)?;
        let roots = if roots.is_empty() {
            view.config.roots.clone()
        } else {
            roots
        };
        let sess = &self.sess;
        py.detach(|| {
            let v = view.view();
            let r = sess.analyze_view(&v, &analyses, &roots, &params, &profile, top, false)?;
            let out: serde_json::Map<String, Value> = r
                .outputs
                .iter()
                .map(|(n, o)| (n.clone(), output_json(sess, o)))
                .collect();
            Ok::<_, String>(Value::Object(out).to_string())
        })
        .map_err(fail)
    }

    /// Stores an analysis output (JSON as `covalence.LeanGraphDatabase.analyze` returns
    /// per analysis) under a scope; returns the run id. The viewer shows the
    /// scores under "Top" and the metrics under "Metrics".
    #[pyo3(signature = (scope, analysis, output, params = None, filter = None))]
    fn store(
        &self,
        scope: &str,
        analysis: &str,
        output: &str,
        params: Option<String>,
        filter: Option<String>,
    ) -> PyResult<i64> {
        let v: Value = serde_json::from_str(output).map_err(fail)?;
        let o = output_from_json(&self.sess, analysis, &v)?;
        let params: Value = params
            .map(|p| serde_json::from_str(&p))
            .transpose()
            .map_err(fail)?
            .unwrap_or_else(|| json!({}));
        self.sess
            .store_output(
                scope,
                analysis,
                &params,
                filter.as_deref().unwrap_or("python"),
                &o,
            )
            .map_err(fail)
    }

    /// The cone of some declarations (keys) on the raw graph.
    #[pyo3(signature = (roots, mode = "statement", subjects = Vec::new(), trust = Vec::new(), trust_profile = None, reverse = false))]
    #[allow(clippy::too_many_arguments)]
    fn cone(
        &self,
        py: Python<'_>,
        roots: Vec<String>,
        mode: &str,
        subjects: Vec<String>,
        trust: Vec<String>,
        trust_profile: Option<PathBuf>,
        reverse: bool,
    ) -> PyResult<Vec<String>> {
        let mode = match mode {
            "statement" => ConeMode::Statement,
            "proof" => ConeMode::Proof,
            m => return Err(fail(format!("unknown mode {m} (statement, proof)"))),
        };
        let profile = load_profile(trust_profile.as_deref(), &trust).map_err(fail)?;
        let sess = &self.sess;
        let ids = py
            .detach(|| sess.cone(&roots, mode, &subjects, &profile, reverse))
            .map_err(fail)?;
        Ok(ids
            .into_iter()
            .map(|d| sess.graph.key(d).into_owned())
            .collect())
    }

    /// A shortest dependency path between two declarations in a view.
    fn path_between(&self, view: &PyView, a: &str, b: &str) -> PyResult<Option<Vec<String>>> {
        let p = self.sess.path(&view.config, a, b).map_err(fail)?;
        Ok(p.map(|p| {
            p.into_iter()
                .map(|d| self.sess.graph.key(d).into_owned())
                .collect()
        }))
    }

    /// One declaration's record, as JSON.
    fn decl(&self, key: &str) -> PyResult<String> {
        let g = &self.sess.graph;
        let d = g
            .decl(key)
            .ok_or_else(|| PyKeyError::new_err(key.to_owned()))?;
        let x = &g.decls[d as usize];
        let uses = |k: EdgeKind| -> Vec<String> {
            self.sess
                .out
                .edges(d)
                .filter(|e| e.1 == k)
                .map(|e| g.key(e.0).into_owned())
                .collect()
        };
        Ok(json!({
            "key": g.key(d), "name": x.name, "kind": x.kind.as_str(), "subkind": x.subkind(),
            "module": g.module_name(d), "aux": x.aux.map(|a| a.as_str()),
            "parent": x.parent.map(|p| g.key(p).into_owned()),
            "lines": x.lines, "src_bytes": x.src_bytes,
            "type_size": x.type_size, "value_size": x.value_size, "sizes": x.sizes,
            "type_uses": uses(EdgeKind::Type), "value_uses": uses(EdgeKind::Value),
        })
        .to_string())
    }

    /// The names of the analyses, with their descriptions.
    #[staticmethod]
    fn analyses() -> Vec<(String, String, bool)> {
        lean_graph_analyze::registry()
            .iter()
            .map(|a| {
                (
                    a.name().to_owned(),
                    a.describe().to_owned(),
                    a.needs_roots(),
                )
            })
            .collect()
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyView {
    /// Return the number of declarations in this view.
    fn __len__(&self) -> usize {
        self.nodes.len()
    }

    /// The number of (deduplicated) edges.
    fn edge_count(&self) -> usize {
        self.out.len()
    }

    /// The filter configuration, as JSON.
    fn config(&self) -> String {
        self.config.label()
    }

    /// The view in an export format: `json` (`lean-graph.subgraph.v1`),
    /// `node-link` (NetworkX), `graphml`, `sil-graph`.
    fn export(&self, format: &str) -> PyResult<String> {
        use lean_graph_model::export;
        let v = self.view();
        let title = format!("lean-graph: {} declarations", v.len());
        Ok(match format {
            "json" => export::json(&v, &title).to_string(),
            "node-link" => export::node_link(&v, &title).to_string(),
            "graphml" => export::graphml(&v),
            "sil-graph" => export::sil_graph(&v, &title).to_string(),
            f => {
                return Err(fail(format!(
                    "unknown format {f} (json, node-link, graphml, sil-graph)"
                )));
            }
        })
    }

    /// The node keys, in local order.
    fn keys(&self) -> Vec<String> {
        let g = &self.sess.graph;
        self.nodes.iter().map(|&d| g.key(d).into_owned()).collect()
    }

    /// Node columns: strings as lists, numbers as `(bytes, dtype)`.
    fn node_columns<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let g = &self.sess.graph;
        let d = PyDict::new(py);
        let decls: Vec<&lean_graph_model::Decl> =
            self.nodes.iter().map(|&x| &g.decls[x as usize]).collect();
        d.set_item("id", self.keys())?;
        d.set_item(
            "name",
            decls.iter().map(|x| x.name.clone()).collect::<Vec<_>>(),
        )?;
        d.set_item(
            "kind",
            decls.iter().map(|x| x.kind.as_str()).collect::<Vec<_>>(),
        )?;
        d.set_item(
            "subkind",
            decls.iter().map(|x| x.subkind()).collect::<Vec<_>>(),
        )?;
        d.set_item(
            "module",
            self.nodes
                .iter()
                .map(|&x| g.module_name(x))
                .collect::<Vec<_>>(),
        )?;
        d.set_item(
            "package",
            decls
                .iter()
                .map(|x| x.module.and_then(|m| g.modules[m as usize].package.clone()))
                .collect::<Vec<_>>(),
        )?;
        d.set_item(
            "aux",
            decls
                .iter()
                .map(|x| x.aux.map(|a| a.as_str()))
                .collect::<Vec<_>>(),
        )?;
        let u32s = |f: &dyn Fn(&lean_graph_model::Decl) -> u32| -> Vec<u32> {
            decls.iter().map(|x| f(x)).collect()
        };
        let col = |name: &str, bytes: Vec<u8>, dtype: &str| -> PyResult<()> {
            d.set_item(name, (PyBytes::new(py, &bytes), dtype))
        };
        col("members", le_bytes(&self.members, u32::to_le_bytes), "<u4")?;
        col(
            "type_size",
            le_bytes(&u32s(&|x| x.type_size), u32::to_le_bytes),
            "<u4",
        )?;
        col(
            "value_size",
            le_bytes(&u32s(&|x| x.value_size), u32::to_le_bytes),
            "<u4",
        )?;
        let trees = |f: &dyn Fn(&lean_graph_model::Decl) -> u64| -> Vec<u64> {
            decls.iter().map(|x| f(x)).collect()
        };
        col(
            "type_tree",
            le_bytes(&trees(&|x| x.sizes.type_tree), u64::to_le_bytes),
            "<u8",
        )?;
        col(
            "value_tree",
            le_bytes(&trees(&|x| x.sizes.value_tree), u64::to_le_bytes),
            "<u8",
        )?;
        col(
            "type_depth",
            le_bytes(&u32s(&|x| x.sizes.type_depth), u32::to_le_bytes),
            "<u4",
        )?;
        col(
            "value_depth",
            le_bytes(&u32s(&|x| x.sizes.value_depth), u32::to_le_bytes),
            "<u4",
        )?;
        col(
            "type_consts",
            le_bytes(&u32s(&|x| x.sizes.type_consts), u32::to_le_bytes),
            "<u4",
        )?;
        col(
            "value_consts",
            le_bytes(&u32s(&|x| x.sizes.value_consts), u32::to_le_bytes),
            "<u4",
        )?;
        col(
            "lines",
            le_bytes(&u32s(&|x| x.line_count()), u32::to_le_bytes),
            "<u4",
        )?;
        let src: Vec<i64> = decls
            .iter()
            .map(|x| x.src_bytes.map_or(-1, |b| b as i64))
            .collect();
        col("src_bytes", le_bytes(&src, i64::to_le_bytes), "<i8")?;
        Ok(d)
    }

    /// Return source, target, kinds and weight columns in edge order.
    ///
    /// By default, endpoints are row numbers and kinds are masks over
    /// `kind_names`. With `named=True`, endpoints are declaration keys
    /// and each edge has a list of kind names.
    #[pyo3(signature = (*, named = false))]
    fn edge_columns<'py>(&self, py: Python<'py>, named: bool) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        let n = self.nodes.len();
        let mut src = Vec::with_capacity(self.out.len());
        for s in 0..n {
            for _ in self.out_off[s]..self.out_off[s + 1] {
                src.push(s as u32);
            }
        }
        let col = |name: &str, bytes: Vec<u8>, dtype: &str| -> PyResult<()> {
            d.set_item(name, (PyBytes::new(py, &bytes), dtype))
        };
        if named {
            let keys: Vec<_> = self
                .nodes
                .iter()
                .map(|&id| PyString::new(py, &self.sess.graph.key(id)))
                .collect();
            for (name, ids) in [("source", &src), ("target", &self.out)] {
                d.set_item(
                    name,
                    PyList::new(py, ids.iter().map(|&id| &keys[id as usize]))?,
                )?;
            }
            d.set_item(
                "kinds",
                PyList::new(
                    py,
                    self.out_kinds
                        .iter()
                        .copied()
                        .map(lean_graph_model::export::kind_names),
                )?,
            )?;
        } else {
            col("source", le_bytes(&src, u32::to_le_bytes), "<u4")?;
            col("target", le_bytes(&self.out, u32::to_le_bytes), "<u4")?;
            col("kinds", self.out_kinds.clone(), "<u1")?;
        }
        col(
            "weight",
            le_bytes(&self.out_weight, u32::to_le_bytes),
            "<u4",
        )?;
        if !named {
            d.set_item(
                "kind_names",
                EdgeKind::ALL.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
            )?;
        }
        Ok(d)
    }
}

/// Brings a database up to date (as `lean-graph extract`) from a facts
/// JSON file or from search-path roots (`[package=]dir`); returns the
/// statistics as JSON.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature = (db, facts = None, roots = Vec::new(), cache = None, only = Vec::new(), force = false))]
fn lean_graph_extract(
    py: Python<'_>,
    db: PathBuf,
    facts: Option<PathBuf>,
    roots: Vec<String>,
    cache: Option<PathBuf>,
    only: Vec<String>,
    force: bool,
) -> PyResult<String> {
    use lean_graph_store::{
        Db,
        cache::{DirBlobs, default_dir},
        pipeline,
        scan::Root,
        source::{JsonSource, OleanSource, Source},
    };
    py.detach(|| {
        let mut source: Box<dyn Source> = match &facts {
            Some(f) => Box::new(JsonSource::open(f).map_err(fail)?),
            None if !roots.is_empty() => Box::new(OleanSource::new(
                roots.iter().map(|r| Root::parse(r)).collect(),
            )),
            None => return Err(fail("extract: pass facts= or roots=")),
        };
        let mut dbh = Db::open(&db).map_err(fail)?;
        let blobs =
            DirBlobs::new(&cache.unwrap_or_else(default_dir).join("facts")).map_err(fail)?;
        let st =
            pipeline::extract(&mut dbh, &blobs, source.as_mut(), &only, force).map_err(fail)?;
        dbh.set_meta("source", Some(&st.source)).map_err(fail)?;
        let stats = serde_json::to_value(&st).map_err(fail)?;
        dbh.record_run("extract", &json!({ "extract": stats }))
            .map_err(fail)?;
        Ok(stats.to_string())
    })
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(lean_graph_extract, m)?)?;
    m.add_class::<PyDatabase>()?;
    m.add_class::<PyView>()?;
    Ok(())
}
