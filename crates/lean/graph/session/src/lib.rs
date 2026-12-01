#![deny(missing_docs)]
//! An opened lean-graph database, as the CLI and the Python package use it.
//!
//! A [`Session`] holds the database, the loaded [`Graph`] and the database
//! ids of its nodes. It selects filtered views ([`Session::view`]), runs
//! analyses ([`Session::analyze`]), stores their results
//! ([`Session::store`]), and answers cone and path queries by declaration
//! key (a name, or `name@Module` for one of several declarations of a
//! name). Filter configurations, `--set` overrides, analysis parameters and
//! trust profiles are parsed here so that every front end reads them the
//! same way.

use covalence_lib_rand::{RngCore, SeedableRng, rngs::StdRng};
use lean_graph_analyze::Ctx;
use lean_graph_model::{
    DeclId, Graph,
    filter::{Config, Selection},
    output::Output,
    trust::Profile,
    view::{Adj, ConeMode, Cut, View},
};
use lean_graph_store::{Db, db::Ids};
use serde_json::{Value, json};
use std::{path::Path, sync::Mutex, time::Instant};

#[doc = "The res representation."]
pub type Res<T> = Result<T, String>;

fn s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// A filter configuration from an optional file (TOML, or JSON if it ends
/// in `.json`) and `KEY=VALUE` overrides in TOML syntax.
pub fn load_config(file: Option<&Path>, set: &[String]) -> Res<Config> {
    let mut text = match file {
        Some(p) => std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?,
        None => String::new(),
    };
    if file.is_some_and(|p| p.extension().is_some_and(|e| e == "json")) {
        let c = Config::from_json(&text).map_err(s)?;
        if set.is_empty() {
            return Ok(c);
        }
        // Apply overrides through TOML: serialise, append, re-parse.
        text = toml::to_string(&c).map_err(s)?;
    }
    for l in set {
        text.push('\n');
        text.push_str(l);
    }
    Config::from_toml(&dedup_keys(&text)).map_err(s)
}

/// Later top-level `key = …` lines override earlier ones (TOML forbids repeats).
fn dedup_keys(t: &str) -> String {
    let lines: Vec<&str> = t.lines().collect();
    let key = |l: &str| l.split_once('=').map(|(k, _)| k.trim().to_owned());
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if let Some(k) = key(l)
            && !l.trim_start().starts_with('#')
            && lines[i + 1..].iter().any(|m| key(m).as_deref() == Some(&k))
        {
            continue;
        }
        out.push(*l);
    }
    out.join("\n")
}

/// Analysis parameters from `analysis.key=VALUE` lines (VALUE in TOML
/// syntax, else a string).
pub fn parse_params(ps: &[String]) -> Res<serde_json::Map<String, Value>> {
    let mut out = serde_json::Map::new();
    for p in ps {
        let (k, v) = p
            .split_once('=')
            .ok_or_else(|| format!("--param {p}: expected analysis.key=value"))?;
        let (a, key) = k
            .split_once('.')
            .ok_or_else(|| format!("--param {p}: expected analysis.key=value"))?;
        let v: toml::Value = toml::from_str(&format!("x = {v}"))
            .map(|t: toml::Table| t["x"].clone())
            .unwrap_or_else(|_| toml::Value::String(v.to_owned()));
        let v: Value = serde_json::to_value(v).map_err(s)?;
        out.entry(a.to_owned())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .unwrap()
            .insert(key.to_owned(), v);
    }
    Ok(out)
}

/// A trust profile from an optional TOML file plus extra patterns.
pub fn load_profile(file: Option<&Path>, extra: &[String]) -> Res<Profile> {
    let mut p = match file {
        Some(f) => {
            let text = std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?;
            Profile::from_toml(&text).map_err(|e| format!("{}: {e}", f.display()))?
        }
        None => Profile::default(),
    };
    p.trust.extend(extra.iter().cloned());
    Ok(p)
}

/// What [`Session::analyze`] produced.
pub struct Results {
    #[doc = "The metrics recorded for this value."]
    pub metrics: Vec<(String, f64)>,
    #[doc = "The outputs recorded for this value."]
    pub outputs: Vec<(String, Output)>,
    /// Seconds per analysis.
    pub timings: Vec<(String, f64)>,
}

impl Results {
    /// The `lean-graph.metrics.v1` summary.
    pub fn summary(&self, cfg: &Config, trust: &Profile) -> Value {
        let m: serde_json::Map<String, Value> = self
            .metrics
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        json!({
            "schema": "lean-graph.metrics.v1",
            "filter": cfg,
            "trust": trust,
            "analyses": self.outputs.iter().map(|o| o.0.clone()).collect::<Vec<_>>(),
            "metrics": m,
        })
    }
}

/// An opened database and its graph.
pub struct Session {
    #[doc = "The db recorded for this value."]
    pub db: Mutex<Db>,
    #[doc = "The underlying declaration dependency graph."]
    pub graph: Graph,
    #[doc = "The ids recorded for this value."]
    pub ids: Ids,
    #[doc = "Targets of outgoing edges."]
    pub out: Adj,
    #[doc = "Sources of incoming edges."]
    pub inn: Adj,
}

impl Session {
    /// Opens a database and loads its graph.
    pub fn open(path: &Path) -> Res<Session> {
        if !path.exists() {
            return Err(format!(
                "{}: no database (run `lean-graph extract` first)",
                path.display()
            ));
        }
        let db = Db::open(path).map_err(s)?;
        let (graph, ids) = db.load().map_err(s)?;
        let out = Adj::new(&graph, false);
        let inn = Adj::new(&graph, true);
        Ok(Session {
            db: Mutex::new(db),
            graph,
            ids,
            out,
            inn,
        })
    }

    /// Opens a database, logging the load time to standard error.
    pub fn open_verbose(path: &Path) -> Res<Session> {
        let t = Instant::now();
        let sess = Session::open(path)?;
        eprintln!(
            "loaded {} declarations, {} edges, {} modules in {:.1}s",
            sess.graph.decls.len(),
            sess.graph.edges.len(),
            sess.graph.modules.len(),
            t.elapsed().as_secs_f64()
        );
        Ok(sess)
    }

    /// The declaration with this key, or an error naming it.
    pub fn decl(&self, key: &str) -> Res<DeclId> {
        self.graph
            .decl(key)
            .ok_or_else(|| format!("`{key}` is not a declaration in the database"))
    }

    /// The filtered, folded view of a configuration.
    pub fn view(&self, cfg: &Config) -> View<'_> {
        Selection::from_config(&self.graph, cfg).view(&self.graph)
    }

    /// Runs analyses (by name; empty = all) on the view of `cfg`. Roots
    /// default to the configuration's.
    #[allow(clippy::too_many_arguments)]
    pub fn analyze(
        &self,
        cfg: &Config,
        names: &[String],
        roots: &[String],
        params: &serde_json::Map<String, Value>,
        trust: &Profile,
        top: usize,
        verbose: bool,
    ) -> Res<Results> {
        let t = Instant::now();
        let v = self.view(cfg);
        if verbose {
            eprintln!(
                "view: {} nodes, {} edges ({:.1}s)",
                v.len(),
                v.edge_count(),
                t.elapsed().as_secs_f64()
            );
        }
        self.analyze_view(&v, names, roots, params, trust, top, verbose)
    }

    /// Run analyses on an existing view with an independently seeded RNG per analysis.
    ///
    /// Each analysis uses `StdRng` and its unsigned 64-bit `seed` parameter
    /// (default 1). Results are reproducible for a fixed generator version, graph,
    /// view ordering and parameters; `StdRng` does not promise version-stable output.
    /// Use [`Self::analyze_view_with_rng`] to choose the generator and state.
    #[allow(clippy::too_many_arguments)]
    pub fn analyze_view(
        &self,
        v: &View,
        names: &[String],
        roots: &[String],
        params: &serde_json::Map<String, Value>,
        trust: &Profile,
        top: usize,
        verbose: bool,
    ) -> Res<Results> {
        self.analyze_view_impl(v, names, roots, params, trust, top, verbose, None)
    }

    /// Run analyses with a caller-owned random stream instead of session seeding.
    ///
    /// The stream is consumed in analysis order; per-analysis `seed` parameters
    /// are ignored. Replay requires the same selection/order and initial state.
    #[allow(clippy::too_many_arguments)]
    pub fn analyze_view_with_rng(
        &self,
        v: &View,
        names: &[String],
        roots: &[String],
        params: &serde_json::Map<String, Value>,
        trust: &Profile,
        top: usize,
        verbose: bool,
        rng: &mut dyn RngCore,
    ) -> Res<Results> {
        self.analyze_view_impl(v, names, roots, params, trust, top, verbose, Some(rng))
    }

    #[allow(clippy::too_many_arguments)]
    fn analyze_view_impl(
        &self,
        v: &View,
        names: &[String],
        roots: &[String],
        params: &serde_json::Map<String, Value>,
        trust: &Profile,
        top: usize,
        verbose: bool,
        mut rng: Option<&mut dyn RngCore>,
    ) -> Res<Results> {
        let root_ids = roots
            .iter()
            .map(|r| self.decl(r))
            .collect::<Res<Vec<_>>>()?;
        let mut res = Results {
            metrics: Vec::new(),
            outputs: Vec::new(),
            timings: Vec::new(),
        };
        let explicit = !names.is_empty() && !names.iter().any(|n| n == "all");
        for a in lean_graph_analyze::select(names)? {
            if a.needs_roots() && root_ids.is_empty() {
                if explicit && verbose {
                    eprintln!("{}: skipped (needs roots)", a.name());
                }
                continue;
            }
            let t = Instant::now();
            let analysis_params = params.get(a.name()).cloned().unwrap_or_else(|| json!({}));
            let seed = analysis_params
                .get("seed")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let mut seeded = StdRng::seed_from_u64(seed);
            let analysis_rng: &mut dyn RngCore = match rng.as_mut() {
                Some(rng) => &mut **rng,
                None => &mut seeded,
            };
            let mut ctx = Ctx {
                graph: &self.graph,
                view: v,
                roots: root_ids.clone(),
                params: analysis_params,
                top,
                trust,
                rng: analysis_rng,
            };
            let out = a.run(&mut ctx);
            let secs = t.elapsed().as_secs_f64();
            if verbose {
                eprintln!("{}: {secs:.2}s", a.name());
            }
            res.timings.push((a.name().to_owned(), secs));
            res.metrics.extend(out.metrics.iter().cloned());
            res.outputs.push((a.name().to_owned(), out));
        }
        Ok(res)
    }

    /// Records a run and stores every output under `scope`; returns the run id.
    pub fn store(
        &self,
        res: &Results,
        scope: &str,
        cfg: &Config,
        params: &serde_json::Map<String, Value>,
        trust: &Profile,
    ) -> Res<i64> {
        let mut db = self.db.lock().unwrap();
        let run = db
            .record_run("analyze", &res.summary(cfg, trust))
            .map_err(s)?;
        for (name, out) in &res.outputs {
            let p = params.get(name).cloned().unwrap_or_else(|| json!({}));
            db.write_analysis(
                &self.ids,
                run,
                scope,
                name,
                &p.to_string(),
                &cfg.label(),
                out,
            )
            .map_err(s)?;
        }
        Ok(run)
    }

    /// Stores one analysis's output (for analyses written elsewhere, e.g.
    /// in Python); returns the run id.
    pub fn store_output(
        &self,
        scope: &str,
        analysis: &str,
        params: &Value,
        filter: &str,
        out: &Output,
    ) -> Res<i64> {
        let mut db = self.db.lock().unwrap();
        let run = db
            .record_run(
                "store",
                &json!({ "analysis": analysis, "scope": scope, "params": params }),
            )
            .map_err(s)?;
        db.write_analysis(
            &self.ids,
            run,
            scope,
            analysis,
            &params.to_string(),
            filter,
            out,
        )
        .map_err(s)?;
        Ok(run)
    }

    /// The cone of some roots on the raw graph: statement or proof mode,
    /// subjects and a trusted base cut it (see `view::Cut`); `reverse`
    /// gives the users instead.
    pub fn cone(
        &self,
        roots: &[String],
        mode: ConeMode,
        subjects: &[String],
        trust: &Profile,
        reverse: bool,
    ) -> Res<Vec<DeclId>> {
        let g = &self.graph;
        let roots = roots
            .iter()
            .map(|r| self.decl(r))
            .collect::<Res<Vec<_>>>()?;
        let mask = if reverse {
            lean_graph_model::view::reverse_cone(g, &self.inn, &roots)
        } else {
            let subjects = subjects
                .iter()
                .map(|r| self.decl(r))
                .collect::<Res<Vec<_>>>()?;
            let cut = Cut::new(g, &subjects, trust.trusted().mask(g));
            lean_graph_model::view::cone_with(g, &self.out, &roots, mode, &cut)
        };
        Ok((0..g.decls.len() as DeclId)
            .filter(|&d| mask[d as usize])
            .collect())
    }

    /// A shortest dependency path in the view of `cfg` (all edge kinds).
    pub fn path(&self, cfg: &Config, from: &str, to: &str) -> Res<Option<Vec<DeclId>>> {
        let mut cfg = cfg.clone();
        cfg.edge_kinds = lean_graph_model::EdgeKind::ALL.to_vec();
        let v = self.view(&cfg);
        let local = |n: &str| -> Res<u32> {
            self.decl(n)
                .ok()
                .and_then(|d| v.local_of(d))
                .ok_or_else(|| format!("`{n}` is not in the view"))
        };
        let (a, b) = (local(from)?, local(to)?);
        Ok(lean_graph_analyze::analyses::shortest_path(&v, a, b)
            .map(|p| p.into_iter().map(|x| v.nodes[x as usize]).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_win() {
        let c = load_config(None, &["fold = \"none\"".into(), "fold = \"aux\"".into()]).unwrap();
        assert_eq!(c.fold, lean_graph_model::view::Fold::Aux);
        let p = parse_params(&[
            "cones.subjects=[\"A\"]".into(),
            "pagerank.damping=0.9".into(),
        ])
        .unwrap();
        assert_eq!(p["cones"]["subjects"][0], "A");
        assert_eq!(p["pagerank"]["damping"], 0.9);
    }
}
