use super::*;

/// In- and out-degree.
pub struct Degree;

impl Analysis for Degree {
    fn name(&self) -> &'static str {
        "degree"
    }
    fn describe(&self) -> &'static str {
        "in/out degree; the most used declarations"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let n = v.len();
        let mut o = Output::default();
        let a = self.name();
        let indeg: Vec<f64> = (0..n as u32).map(|i| v.pred(i).len() as f64).collect();
        let outdeg: Vec<f64> = (0..n as u32).map(|i| v.succ(i).len() as f64).collect();
        let mean = |x: &[f64]| {
            if x.is_empty() {
                0.0
            } else {
                x.iter().sum::<f64>() / x.len() as f64
            }
        };
        o.metric(a, "mean_out", mean(&outdeg));
        o.metric(a, "max_in", indeg.iter().copied().fold(0.0, f64::max));
        o.metric(a, "max_out", outdeg.iter().copied().fold(0.0, f64::max));
        o.metric(a, "gini_in", algo::gini(&indeg));
        o.metric(
            a,
            "density",
            if n > 1 {
                v.edge_count() as f64 / (n as f64 * (n as f64 - 1.0))
            } else {
                0.0
            },
        );
        o.notes.push("most used (in-degree):".into());
        for i in top(&indeg, ctx.top) {
            o.notes
                .push(format!("  {:>6}  {}", indeg[i as usize], describe(ctx, i)));
        }
        o.decl_scores.push((
            "in_degree".into(),
            (0..n).map(|i| (v.nodes[i], indeg[i])).collect(),
        ));
        o.decl_scores.push((
            "out_degree".into(),
            (0..n).map(|i| (v.nodes[i], outdeg[i])).collect(),
        ));
        o
    }
}
