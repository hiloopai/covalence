use super::*;

/// Betweenness centrality (Brandes), estimated from sampled sources.
pub struct Betweenness;

impl Analysis for Betweenness {
    fn name(&self) -> &'static str {
        "betweenness"
    }
    fn describe(&self) -> &'static str {
        "betweenness centrality estimated from `samples` BFS sources (Brandes); params samples, seed"
    }
    fn run(&self, ctx: &Ctx) -> Output {
        let v = ctx.view;
        let n = v.len();
        let mut o = Output::default();
        let samples = ctx.param_usize("samples", 64).min(n);
        let mut seed = ctx.param_usize("seed", 1) as u64 | 1;
        let mut bc = vec![0f64; n];
        let (mut sigma, mut dist, mut delta) = (vec![0f64; n], vec![-1i64; n], vec![0f64; n]);
        let mut order: Vec<u32> = Vec::with_capacity(n);
        for _ in 0..samples {
            // xorshift64 for a reproducible sample.
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let s = (seed % n as u64) as u32;
            order.clear();
            sigma.iter_mut().for_each(|x| *x = 0.0);
            dist.iter_mut().for_each(|x| *x = -1);
            delta.iter_mut().for_each(|x| *x = 0.0);
            sigma[s as usize] = 1.0;
            dist[s as usize] = 0;
            let mut queue = std::collections::VecDeque::from([s]);
            while let Some(x) = queue.pop_front() {
                order.push(x);
                for &t in v.succ(x) {
                    if dist[t as usize] < 0 {
                        dist[t as usize] = dist[x as usize] + 1;
                        queue.push_back(t);
                    }
                    if dist[t as usize] == dist[x as usize] + 1 {
                        sigma[t as usize] += sigma[x as usize];
                    }
                }
            }
            for &w in order.iter().rev() {
                for &t in v.succ(w) {
                    if dist[t as usize] == dist[w as usize] + 1 && sigma[t as usize] > 0.0 {
                        delta[w as usize] +=
                            sigma[w as usize] / sigma[t as usize] * (1.0 + delta[t as usize]);
                    }
                }
                if w != s {
                    bc[w as usize] += delta[w as usize];
                }
            }
        }
        let scale = if samples > 0 {
            n as f64 / samples as f64
        } else {
            0.0
        };
        bc.iter_mut().for_each(|x| *x *= scale);
        o.metric(self.name(), "samples", samples as f64);
        o.metric(self.name(), "gini", algo::gini(&bc));
        o.notes
            .push(format!("highest betweenness ({samples} sampled sources):"));
        for i in top(&bc, ctx.top) {
            o.notes
                .push(format!("  {:>12.0}  {}", bc[i as usize], describe(ctx, i)));
        }
        o.decl_scores.push((
            "betweenness".into(),
            (0..n).map(|x| (v.nodes[x], bc[x])).collect(),
        ));
        o
    }
}
