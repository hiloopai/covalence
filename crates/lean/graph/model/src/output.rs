//! What an analysis produces: scalar metrics with stable names, per-node
//! scores, and groups. The store writes these to `analysis_*` tables; the
//! CLI prints the metrics as `METRIC name=value` lines.

use crate::{DeclId, ModId};
use serde::{Deserialize, Serialize};

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[doc = "The output representation."]
pub struct Output {
    /// `(name, value)`; names are `<analysis>.<metric>`, stable across runs.
    pub metrics: Vec<(String, f64)>,
    /// `(metric, [(declaration, value)])`.
    pub decl_scores: Vec<(String, Vec<(DeclId, f64)>)>,
    /// `(metric, [(module, value)])`.
    pub module_scores: Vec<(String, Vec<(ModId, f64)>)>,
    /// `(group kind, group id, member name, value)`, e.g. communities,
    /// strongly connected components, duplicate clusters.
    pub groups: Vec<(String, String, String, f64)>,
    /// Human-readable lines for reports (top-N lists and the like).
    pub notes: Vec<String>,
}

impl Output {
    #[doc = "Return or compute metric from the supplied inputs."]
    pub fn metric(&mut self, analysis: &str, name: &str, value: f64) {
        self.metrics.push((format!("{analysis}.{name}"), value));
    }
}
