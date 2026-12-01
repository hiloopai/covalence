use super::*;

/// Strongly connected components at declaration and module level.
pub struct Scc;

impl Analysis for Scc {
    fn name(&self) -> &'static str {
        "scc"
    }
    fn describe(&self) -> &'static str {
        "strongly connected components: declarations (mutual blocks), modules (by imports and by uses)"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let g = ctx.graph;
        let mut o = Output::default();
        let a = self.name();
        let (comp, k) = condense(v);
        let mut sizes = vec![0usize; k];
        for &c in &comp {
            sizes[c as usize] += 1;
        }
        let nontrivial: Vec<usize> = (0..k).filter(|&c| sizes[c] > 1).collect();
        o.metric(a, "decl_nontrivial", nontrivial.len() as f64);
        o.metric(
            a,
            "decl_largest",
            sizes.iter().copied().max().unwrap_or(0) as f64,
        );
        o.metric(
            a,
            "decl_in_nontrivial",
            nontrivial.iter().map(|&c| sizes[c]).sum::<usize>() as f64,
        );
        let mut big: Vec<usize> = nontrivial.clone();
        big.sort_by_key(|&c| std::cmp::Reverse(sizes[c]));
        o.notes.push(format!(
            "{} non-trivial declaration SCCs; largest:",
            nontrivial.len()
        ));
        for &c in big.iter().take(ctx.top.min(10)) {
            let first = (0..v.len()).find(|&x| comp[x] as usize == c).unwrap();
            o.notes.push(format!(
                "  {:>4}  e.g. {}",
                sizes[c],
                describe(ctx, first as u32)
            ));
        }
        for x in 0..v.len() {
            if sizes[comp[x] as usize] > 1 {
                o.groups.push((
                    "decl_scc".into(),
                    format!("scc{}", comp[x]),
                    ctx.name(x as u32),
                    1.0,
                ));
            }
        }
        // Modules: the import graph, and the graph of modules induced by view edges.
        let nm = g.modules.len();
        let mut imp: Vec<Vec<u32>> = vec![Vec::new(); nm];
        for &(s, t, _) in &g.imports {
            imp[s as usize].push(t);
        }
        let (mc, mk) = algo::scc(nm, &|m| imp[m as usize].clone());
        let mut ms = vec![0usize; mk];
        for &c in &mc {
            ms[c as usize] += 1;
        }
        o.metric(
            a,
            "import_nontrivial",
            ms.iter().filter(|&&s| s > 1).count() as f64,
        );
        let mut uses: Vec<FxHashSet<u32>> = vec![FxHashSet::default(); nm];
        for x in 0..v.len() as u32 {
            let Some(sm) = v.decl(x).module else { continue };
            for &t in v.succ(x) {
                if let Some(tm) = v.decl(t).module
                    && tm != sm
                {
                    uses[sm as usize].insert(tm);
                }
            }
        }
        let (uc, uk) = algo::scc(nm, &|m| uses[m as usize].iter().copied().collect());
        let mut us = vec![0usize; uk];
        for &c in &uc {
            us[c as usize] += 1;
        }
        o.metric(
            a,
            "use_nontrivial",
            us.iter().filter(|&&s| s > 1).count() as f64,
        );
        o
    }
}
