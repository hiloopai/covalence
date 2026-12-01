use super::*;

/// PageRank: rank flows from users to what they use.
pub struct PageRank;

impl Analysis for PageRank {
    fn name(&self) -> &'static str {
        "pagerank"
    }
    fn describe(&self) -> &'static str {
        "PageRank along use edges (load-bearing declarations); params damping, iterations"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let n = v.len();
        let mut o = Output::default();
        let a = self.name();
        let (r, it) = algo::pagerank(
            n,
            &csr(v),
            ctx.param_f64("damping", 0.85),
            ctx.param_usize("iterations", 100),
            1e-10,
        );
        o.metric(a, "iterations", it as f64);
        o.metric(a, "gini", algo::gini(&r));
        let t = top(&r, 10);
        o.metric(
            a,
            "top10_share",
            t.iter().map(|&i| r[i as usize]).sum::<f64>(),
        );
        o.notes.push("load-bearing (PageRank):".into());
        for i in top(&r, ctx.top) {
            o.notes.push(format!(
                "  {:.5}  {}",
                r[i as usize] * n as f64 / 1000.0,
                describe(ctx, i)
            ));
        }
        o.decl_scores.push((
            "pagerank".into(),
            (0..n).map(|i| (v.nodes[i], r[i])).collect(),
        ));
        o
    }
}
