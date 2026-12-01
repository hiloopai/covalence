#![deny(missing_docs)]
//! Analyses of a lean-graph [`View`], as plug-ins.
//!
//! An [`Analysis`] has a stable name, reads its parameters from a JSON
//! object, and returns an [`Output`]: scalar metrics named
//! `<analysis>.<metric>` (the piloop metrics contract, see the README),
//! per-declaration and per-module scores, groups and report lines.
//! [`registry`] lists the built-in analyses; to add one, write one file in
//! [`analyses`] and add one line to its list (see the module docs).

pub mod algo;
pub mod analyses;

use lean_graph_model::{DeclId, Graph, output::Output, trust::Profile, view::View};
use serde_json::Value;

/// What an analysis runs on.
pub struct Ctx<'a, 'g> {
    #[doc = "The underlying declaration dependency graph."]
    pub graph: &'g Graph,
    #[doc = "The filtered graph view."]
    pub view: &'a View<'g>,
    /// Root declarations (from the analysis's `roots` parameter, else the
    /// filter's roots), as graph ids.
    pub roots: Vec<DeclId>,
    /// This analysis's parameters (a JSON object, possibly empty).
    pub params: Value,
    /// How many entries top-N report lines show.
    pub top: usize,
    /// The trusted base and libraries (`--trust`, `--trust-profile`).
    pub trust: &'a Profile,
    /// Caller-owned random stream for sampled analyses.
    ///
    /// Callers choose the generator and seed. Replay requires the same graph,
    /// view ordering, parameters, generator implementation and initial RNG state.
    pub rng: &'a mut dyn covalence_lib_rand::RngCore,
}

impl Ctx<'_, '_> {
    #[doc = "Read a floating-point analysis parameter, falling back to the supplied default."]
    pub fn param_f64(&self, k: &str, default: f64) -> f64 {
        self.params
            .get(k)
            .and_then(Value::as_f64)
            .unwrap_or(default)
    }

    #[doc = "Read an unsigned analysis parameter, falling back to the supplied default."]
    pub fn param_usize(&self, k: &str, default: usize) -> usize {
        self.params
            .get(k)
            .and_then(Value::as_u64)
            .map_or(default, |x| x as usize)
    }

    #[doc = "Read a string analysis parameter, falling back to the supplied default."]
    pub fn param_str<'p>(&'p self, k: &str, default: &'p str) -> &'p str {
        self.params
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or(default)
    }

    /// The key of a view node: its name, or `name@Module` for one of
    /// several declarations of a name.
    pub fn name(&self, v: u32) -> String {
        self.graph.key(self.view.nodes[v as usize]).into_owned()
    }

    /// A string-list parameter.
    pub fn param_strs(&self, k: &str) -> Vec<String> {
        self.params
            .get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    }
}

#[doc = "The analysis representation."]
pub trait Analysis {
    /// Stable name; prefixes every metric.
    fn name(&self) -> &'static str;
    /// One line for `--help`-style listings.
    fn describe(&self) -> &'static str;
    /// Whether it needs roots (it is skipped, with a note, without them).
    fn needs_roots(&self) -> bool {
        false
    }
    #[doc = "Run this analysis on the supplied graph context."]
    fn run(&self, ctx: &mut Ctx) -> Output;
}

pub use analyses::registry;

/// Looks up analyses by name (`all` = every one).
pub fn select(names: &[String]) -> Result<Vec<Box<dyn Analysis>>, String> {
    let all = registry();
    if names.is_empty() || names.iter().any(|n| n == "all") {
        return Ok(all);
    }
    let mut out = Vec::new();
    for n in names {
        let Some(i) = registry().iter().position(|a| a.name() == n) else {
            let known: Vec<_> = all.iter().map(|a| a.name()).collect();
            return Err(format!(
                "unknown analysis `{n}` (known: {})",
                known.join(", ")
            ));
        };
        out.push(registry().swap_remove(i));
    }
    Ok(out)
}

/// A metric value formatted for `METRIC name=value` lines: integers without
/// a fraction, others with up to 6 significant decimals.
pub fn format_value(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// A metric-name-safe form of a declaration name (`.` and other
/// punctuation become `_`).
pub fn metric_key(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
