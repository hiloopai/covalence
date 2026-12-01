use super::*;

/// Longest dependency chains.
pub struct Chains;

impl Analysis for Chains {
    fn name(&self) -> &'static str {
        "chains"
    }
    fn describe(&self) -> &'static str {
        "longest dependency chains (heights in the SCC condensation)"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let n = v.len();
        let mut o = Output::default();
        let a = self.name();
        let (comp, k) = condense(v);
        // Components are numbered so successors come first: one pass computes heights.
        let mut members: Vec<Vec<u32>> = vec![Vec::new(); k];
        for x in 0..n as u32 {
            members[comp[x as usize] as usize].push(x);
        }
        let mut height = vec![0u32; k];
        let mut next = vec![u32::MAX; k];
        for c in 0..k {
            let mut best = 0;
            let mut arg = u32::MAX;
            for &x in &members[c] {
                for t in family_succ(v, x) {
                    let tc = comp[t as usize] as usize;
                    if tc != c && height[tc] + 1 > best {
                        best = height[tc] + 1;
                        arg = tc as u32;
                    }
                }
            }
            height[c] = best;
            next[c] = arg;
        }
        let h: Vec<f64> = (0..n)
            .map(|x| height[comp[x] as usize] as f64 + 1.0)
            .collect();
        let longest = h.iter().copied().fold(0.0, f64::max);
        let mut sorted = h.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        o.metric(a, "longest", longest);
        o.metric(
            a,
            "mean_height",
            if n > 0 {
                h.iter().sum::<f64>() / n as f64
            } else {
                0.0
            },
        );
        o.metric(
            a,
            "p90_height",
            sorted.get(n * 9 / 10).copied().unwrap_or(0.0),
        );
        if let Some(start) = (0..k).max_by_key(|&c| height[c]) {
            o.notes
                .push(format!("longest chain ({longest} declarations):"));
            let mut c = start as u32;
            while c != u32::MAX {
                let x = members[c as usize][0];
                o.notes.push(format!("  {}", describe(ctx, x)));
                c = next[c as usize];
            }
        }
        o.decl_scores.push((
            "height".into(),
            (0..n).map(|x| (v.nodes[x], h[x])).collect(),
        ));
        o
    }
}
