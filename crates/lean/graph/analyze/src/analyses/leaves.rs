use super::*;

/// Leaves (unused within the view) and dead mass relative to roots.
pub struct Leaves;

impl Analysis for Leaves {
    fn name(&self) -> &'static str {
        "leaves"
    }
    fn describe(&self) -> &'static str {
        "leaves (nothing in the view uses them) and dead mass (outside every root's proof cone), per module"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let n = v.len();
        let mut o = Output::default();
        let a = self.name();
        let roots: Vec<u32> = local_roots(ctx).into_iter().map(|r| r.1).collect();
        let leaf: Vec<bool> = (0..n as u32)
            .map(|x| v.pred(x).is_empty() && !roots.contains(&x))
            .collect();
        let dead: Option<Vec<bool>> = (!roots.is_empty()).then(|| {
            let c = view_cone(v, &roots, ConeMode::Proof);
            c.iter().map(|&b| !b).collect()
        });
        let count = |m: &[bool], k: Option<Kind>| {
            (0..n)
                .filter(|&x| m[x] && k.is_none_or(|k| v.decl(x as u32).kind == k))
                .count() as f64
        };
        o.metric(a, "count", count(&leaf, None));
        o.metric(
            a,
            "fraction",
            if n > 0 {
                count(&leaf, None) / n as f64
            } else {
                0.0
            },
        );
        o.metric(a, "theorems", count(&leaf, Some(Kind::Theorem)));
        o.metric(a, "defs", count(&leaf, Some(Kind::Def)));
        if let Some(d) = &dead {
            o.metric(a, "dead", count(d, None));
            o.metric(
                a,
                "dead_fraction",
                if n > 0 {
                    count(d, None) / n as f64
                } else {
                    0.0
                },
            );
            o.metric(a, "dead_theorems", count(d, Some(Kind::Theorem)));
            o.metric(a, "dead_defs", count(d, Some(Kind::Def)));
            let dead_lines: u64 = (0..n as u32)
                .filter(|&x| d[x as usize])
                .map(|x| lines_of(v, x))
                .sum();
            o.metric(a, "dead_lines", dead_lines as f64);
        }
        // Per module.
        let mut per: FxHashMap<ModId, (usize, usize, usize)> = FxHashMap::default();
        for x in 0..n {
            if let Some(m) = v.decl(x as u32).module {
                let e = per.entry(m).or_default();
                e.0 += 1;
                e.1 += leaf[x] as usize;
                e.2 += dead.as_ref().is_some_and(|d| d[x]) as usize;
            }
        }
        let mut rows: Vec<(f64, ModId, usize)> = per
            .iter()
            .filter(|(_, c)| c.0 >= 5)
            .map(|(m, c)| (c.1 as f64 / c.0 as f64, *m, c.0))
            .collect();
        rows.sort_by(|x, y| y.0.partial_cmp(&x.0).unwrap().then(x.1.cmp(&y.1)));
        o.notes
            .push("modules with the highest leaf share (≥ 5 decls):".into());
        for (f, m, c) in rows.iter().take(ctx.top) {
            o.notes.push(format!(
                "  {:>5.1}%  of {c:>4}  {}",
                f * 100.0,
                ctx.graph.modules[*m as usize].name
            ));
        }
        o.module_scores.push((
            "leaf_fraction".into(),
            per.iter()
                .map(|(m, c)| (*m, c.1 as f64 / c.0 as f64))
                .collect(),
        ));
        if dead.is_some() {
            o.module_scores.push((
                "dead_fraction".into(),
                per.iter()
                    .map(|(m, c)| (*m, c.2 as f64 / c.0 as f64))
                    .collect(),
            ));
        }
        o.decl_scores.push((
            "leaf".into(),
            (0..n)
                .filter(|&x| leaf[x])
                .map(|x| (v.nodes[x], 1.0))
                .collect(),
        ));
        o
    }
}
