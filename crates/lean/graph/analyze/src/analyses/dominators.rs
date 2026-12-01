use super::*;

/// Dominator trees of the roots' cones: gateways.
pub struct Dominators;

impl Analysis for Dominators {
    fn name(&self) -> &'static str {
        "dominators"
    }
    fn describe(&self) -> &'static str {
        "dominator trees of each root's statement and proof cones; gateways (largest dominated sub-cones); param subjects"
    }
    fn needs_roots(&self) -> bool {
        true
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let n = v.len();
        let mut o = Output::default();
        let a = self.name();
        let subj = subjects(ctx);
        for (name, r) in local_roots(ctx) {
            let key = metric_key(&name);
            let allowed = raw_statement_mask(ctx, r, &subj);
            for (mode, label) in [
                (ConeMode::Statement, "statement"),
                (ConeMode::Proof, "proof"),
            ] {
                let roots = [r];
                let spec = ConeSpec {
                    roots: &roots,
                    mode,
                    subjects: &subj,
                    allowed: (mode == ConeMode::Statement).then_some(allowed.as_slice()),
                };
                let succ = |x: u32| spec.succ(v, x);
                let idom = algo::dominators(n, r, &succ);
                // Dominated sub-tree sizes, by accumulating up the tree.
                let reach: Vec<u32> = (0..n as u32)
                    .filter(|&x| idom[x as usize] != u32::MAX)
                    .collect();
                let mut depth = vec![0u32; n];
                let mut order = reach.clone();
                for &x in &reach {
                    let mut d = 0;
                    let mut y = x;
                    while y != r {
                        y = idom[y as usize];
                        d += 1;
                    }
                    depth[x as usize] = d;
                }
                order.sort_by_key(|&x| std::cmp::Reverse(depth[x as usize]));
                let mut size = vec![0f64; n];
                for &x in &order {
                    size[x as usize] += 1.0;
                    if x != r {
                        let p = idom[x as usize] as usize;
                        size[p] += size[x as usize];
                    }
                }
                let total = reach.len() as f64;
                let mut cand: Vec<f64> = size.clone();
                cand[r as usize] = 0.0;
                let gate = top(&cand, ctx.top);
                let max = gate.first().map_or(0.0, |&g| cand[g as usize]);
                o.metric(a, &format!("{key}.{label}_max_dominated"), max);
                o.metric(
                    a,
                    &format!("{key}.{label}_max_dominated_share"),
                    if total > 0.0 { max / total } else { 0.0 },
                );
                o.metric(
                    a,
                    &format!("{key}.{label}_depth"),
                    reach.iter().map(|&x| depth[x as usize]).max().unwrap_or(0) as f64,
                );
                o.metric(
                    a,
                    &format!("{key}.{label}_gateways"),
                    (0..n)
                        .filter(|&x| x != r as usize && size[x] >= 0.05 * total && size[x] > 1.0)
                        .count() as f64,
                );
                o.notes
                    .push(format!("gateways of {name} ({label} cone, {total} decls):"));
                for g in gate.iter().filter(|&&g| cand[g as usize] > 1.0) {
                    o.notes
                        .push(format!("  {:>6}  {}", cand[*g as usize], describe(ctx, *g)));
                }
                o.decl_scores.push((
                    format!("{label}_dominated"),
                    reach
                        .iter()
                        .map(|&x| (v.nodes[x as usize], size[x as usize]))
                        .collect(),
                ));
            }
        }
        o
    }
}
