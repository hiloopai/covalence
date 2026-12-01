use super::*;

/// k-core decomposition of the undirected view.
pub struct KCore;

impl Analysis for KCore {
    fn name(&self) -> &'static str {
        "kcore"
    }
    fn describe(&self) -> &'static str {
        "k-core decomposition (dense tangles); degeneracy and the innermost core"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let mut o = Output::default();
        let a = self.name();
        let g = csr(v).undirected();
        let core = algo::core_numbers(&g);
        let k = core.iter().copied().max().unwrap_or(0);
        let inner: Vec<u32> = (0..v.len() as u32)
            .filter(|&x| core[x as usize] == k)
            .collect();
        o.metric(a, "degeneracy", k as f64);
        o.metric(a, "inner_core_size", inner.len() as f64);
        o.metric(
            a,
            "mean_core",
            if core.is_empty() {
                0.0
            } else {
                core.iter().map(|&c| c as f64).sum::<f64>() / core.len() as f64
            },
        );
        let mut mods: FxHashMap<&str, usize> = FxHashMap::default();
        for &x in &inner {
            *mods
                .entry(ctx.graph.module_name(v.nodes[x as usize]))
                .or_default() += 1;
        }
        let mut mods: Vec<_> = mods.into_iter().collect();
        mods.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(y.0)));
        o.notes.push(format!(
            "innermost core (k = {k}, {} decls), by module:",
            inner.len()
        ));
        for (m, c) in mods.iter().take(ctx.top) {
            o.notes.push(format!("  {c:>5}  {m}"));
        }
        o.decl_scores.push((
            "core".into(),
            (0..v.len()).map(|x| (v.nodes[x], core[x] as f64)).collect(),
        ));
        o
    }
}
