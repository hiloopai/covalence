use super::*;
use covalence_lib_rand::RngCore;

/// Betweenness centrality (Brandes), estimated from sampled sources.
pub struct Betweenness;

impl Analysis for Betweenness {
    fn name(&self) -> &'static str {
        "betweenness"
    }
    fn describe(&self) -> &'static str {
        "betweenness centrality estimated from `samples` BFS sources (Brandes); param samples; RNG supplied by the context"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let n = v.len();
        let mut o = Output::default();
        let samples = ctx.param_usize("samples", 64).min(n);
        let mut bc = vec![0f64; n];
        let (mut sigma, mut dist, mut delta) = (vec![0f64; n], vec![-1i64; n], vec![0f64; n]);
        let mut order: Vec<u32> = Vec::with_capacity(n);
        for _ in 0..samples {
            let s = sample_source(ctx.rng, n as u64) as u32;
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

// Reject the incomplete final interval so every index has the same number
// of preimages. The bound is nonzero whenever the sampling loop runs.
fn sample_source(rng: &mut dyn RngCore, bound: u64) -> u64 {
    let max = u64::MAX - bound.wrapping_neg() % bound;
    loop {
        let draw = rng.next_u64();
        if draw <= max {
            return draw % bound;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_lib_rand::{SeedableRng, rngs::StdRng};
    use lean_graph_model::{Decl, Edge, Graph, trust::Profile, view::ALL_KINDS};
    use serde_json::json;

    #[derive(Default)]
    struct ZeroRng {
        draws: usize,
    }
    impl RngCore for ZeroRng {
        fn next_u32(&mut self) -> u32 {
            self.draws += 1;
            0
        }
        fn next_u64(&mut self) -> u64 {
            self.draws += 1;
            0
        }
        fn fill_bytes(&mut self, dest: &mut [u8]) {
            self.draws += 1;
            dest.fill(0);
        }
    }
    fn chain(n: u32) -> Graph {
        let mut g = Graph::default();
        g.decls = (0..n).map(|i| Decl::external(format!("d{i}"))).collect();
        g.edges = (1..n)
            .map(|i| Edge {
                src: i - 1,
                dst: i,
                kind: EdgeKind::Value,
            })
            .collect();
        g.index();
        g
    }
    fn run(g: &Graph, rng: &mut dyn RngCore, samples: usize) -> Output {
        let v = View::build(
            g,
            &vec![true; g.decls.len()],
            &(0..g.decls.len() as u32).collect::<Vec<_>>(),
            ALL_KINDS,
            &|_| true,
        );
        Betweenness.run(&mut Ctx {
            graph: g,
            view: &v,
            roots: vec![],
            params: json!({"samples": samples, "seed": 999}),
            top: 0,
            trust: &Profile::default(),
            rng,
        })
    }
    #[test]
    fn caller_rng_determines_sources_without_internal_reseeding() {
        let mut rng = ZeroRng::default();
        let out = run(&chain(3), &mut rng, 1);
        // Source zero reaches the whole chain; its middle node gets scaled credit.
        assert_eq!(out.decl_scores[0].1, vec![(0, 0.0), (1, 3.0), (2, 0.0)]);
        assert!(rng.draws > 0);
    }
    #[test]
    fn empty_views_and_zero_samples_do_not_consume_randomness() {
        let mut rng = ZeroRng::default();
        assert!(run(&chain(0), &mut rng, 64).decl_scores[0].1.is_empty());
        assert!(
            run(&chain(3), &mut rng, 0).decl_scores[0]
                .1
                .iter()
                .all(|(_, s)| *s == 0.0)
        );
        assert_eq!(rng.draws, 0);
    }
    #[test]
    fn replaying_caller_state_reproduces_outputs() {
        let g = chain(12);
        let mut a = StdRng::seed_from_u64(0);
        let mut b = a.clone();
        let first = run(&g, &mut a, 7);
        let replay = run(&g, &mut b, 7);
        assert_eq!(first.decl_scores, replay.decl_scores);
        assert_eq!(first.metrics, replay.metrics);
        assert_eq!(a.next_u64(), b.next_u64());
    }
}
