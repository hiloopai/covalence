use super::*;
use lean_graph_model::aux;

/// Elaborated size against source size.
///
/// A declaration's elaborated form is its type and value plus those of the
/// helpers folded into it (matchers, abstracted proofs, equation lemmas,
/// structural recursion). Sizes are in expression nodes: the DAG size
/// (distinct objects, as stored) and the tree size (every occurrence of a
/// shared subterm counted). The source size is the bytes of its source range
/// (lines when the `.lean` file was not found).
///
/// Tree sizes saturate (stored as at most 2⁶³ − 1): saturated declarations
/// are listed but left out of the totals and ratios, and counted in
/// `decls_saturated`.
pub struct Blowup;

/// The largest tree size the store keeps exactly.
const SATURATED: u64 = i64::MAX as u64;

fn tree_text(t: u64) -> String {
    if t >= SATURATED {
        "≥9.2e18".into()
    } else {
        t.to_string()
    }
}

#[derive(Default, Clone, Copy)]
struct Agg {
    dag: u64,
    tree: u64,
    depth: u32,
}

impl Analysis for Blowup {
    fn name(&self) -> &'static str {
        "blowup"
    }
    fn describe(&self) -> &'static str {
        "elaborated vs source size per declaration (helpers folded in): tree and DAG nodes per source byte, sharing, depth; the top offenders; param min_bytes"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let g = ctx.graph;
        let n = v.len();
        let a = self.name();
        let mut o = Output::default();
        let min_bytes = ctx.param_usize("min_bytes", 40) as f64;
        let mut agg = vec![Agg::default(); n];
        for (d, decl) in g.decls.iter().enumerate() {
            if decl.module.is_none() {
                continue;
            }
            let Some(l) = v
                .local_of(d as u32)
                .or_else(|| v.local_of(aux::root(g, d as u32)))
            else {
                continue;
            };
            let x = &mut agg[l as usize];
            x.dag += decl.type_size as u64 + decl.value_size as u64;
            x.tree = x
                .tree
                .saturating_add(decl.sizes.type_tree)
                .saturating_add(decl.sizes.value_tree);
            x.depth = x.depth.max(decl.sizes.type_depth).max(decl.sizes.value_depth);
        }
        let bytes: Vec<f64> = (0..n as u32)
            .map(|i| v.decl(i).src_bytes.map_or(0.0, |b| b as f64))
            .collect();
        let lines: Vec<f64> = (0..n as u32).map(|i| v.decl(i).line_count() as f64).collect();
        let with_src = bytes.iter().filter(|&&b| b > 0.0).count();
        let saturated = |i: u32| agg[i as usize].tree >= SATURATED;
        let measured: Vec<u32> = (0..n as u32)
            .filter(|&i| bytes[i as usize] >= min_bytes && !saturated(i))
            .collect();
        let tree: Vec<f64> = agg.iter().map(|x| x.tree as f64).collect();
        let dag: Vec<f64> = agg.iter().map(|x| x.dag as f64).collect();
        let ratio = |xs: &[f64], den: &[f64]| -> Vec<f64> {
            (0..n)
                .map(|i| if den[i] > 0.0 { xs[i] / den[i] } else { 0.0 })
                .collect()
        };
        let tpb = ratio(&tree, &bytes);
        let dpb = ratio(&dag, &bytes);
        let tpl = ratio(&tree, &lines);
        let sharing = ratio(&tree, &dag);
        let sum = |xs: &[f64], sel: &[u32]| sel.iter().map(|&i| xs[i as usize]).sum::<f64>();
        let (sb, st, sd) = (sum(&bytes, &measured), sum(&tree, &measured), sum(&dag, &measured));
        o.metric(a, "decls_with_source", with_src as f64);
        o.metric(a, "decls_measured", measured.len() as f64);
        o.metric(
            a,
            "decls_saturated",
            (0..n as u32).filter(|&i| saturated(i)).count() as f64,
        );
        o.metric(a, "src_bytes", sb);
        o.metric(a, "tree_nodes", st);
        o.metric(a, "dag_nodes", sd);
        o.metric(a, "tree_per_byte", if sb > 0.0 { st / sb } else { 0.0 });
        o.metric(a, "dag_per_byte", if sb > 0.0 { sd / sb } else { 0.0 });
        o.metric(a, "sharing", if sd > 0.0 { st / sd } else { 0.0 });
        let mut r: Vec<f64> = measured.iter().map(|&i| tpb[i as usize]).collect();
        r.sort_by(|x, y| x.partial_cmp(y).unwrap());
        let q = |p: f64| r.get(((r.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(0.0);
        o.metric(a, "median_tree_per_byte", q(0.5));
        o.metric(a, "p99_tree_per_byte", q(0.99));
        o.metric(a, "max_tree_per_byte", r.last().copied().unwrap_or(0.0));
        o.metric(
            a,
            "max_depth",
            agg.iter().map(|x| x.depth).max().unwrap_or(0) as f64,
        );
        let line = |i: u32| {
            format!(
                "  {:>11} tree/B {:>8.1} dag/B {:>12} tree {:>9} dag {:>7} B {:>5} deep  {}",
                if saturated(i) {
                    "huge".to_owned()
                } else {
                    format!("{:.1}", tpb[i as usize])
                },
                dpb[i as usize],
                tree_text(agg[i as usize].tree),
                agg[i as usize].dag,
                bytes[i as usize],
                agg[i as usize].depth,
                describe(ctx, i)
            )
        };
        let masked = |xs: &[f64]| -> Vec<f64> {
            (0..n)
                .map(|i| {
                    if bytes[i] >= min_bytes && !saturated(i as u32) {
                        xs[i]
                    } else {
                        0.0
                    }
                })
                .collect()
        };
        o.notes.push(format!(
            "largest elaborated/source blow-ups (tree nodes per source byte, ≥ {min_bytes} source bytes):"
        ));
        for i in top(&masked(&tpb), ctx.top) {
            if tpb[i as usize] > 0.0 {
                o.notes.push(line(i));
            }
        }
        let defs = |xs: &[f64]| -> Vec<f64> {
            (0..n)
                .map(|i| {
                    if v.decl(i as u32).kind == Kind::Theorem {
                        0.0
                    } else {
                        xs[i]
                    }
                })
                .collect()
        };
        o.notes.push(format!(
            "largest blow-ups among definitions, inductives and other non-theorems (tree nodes per source byte, ≥ {min_bytes} source bytes):"
        ));
        for i in top(&defs(&masked(&tpb)), ctx.top) {
            if tpb[i as usize] > 0.0 {
                o.notes.push(line(i));
            }
        }
        o.notes.push(format!(
            "largest stored blow-ups (DAG nodes per source byte, ≥ {min_bytes} source bytes):"
        ));
        for i in top(&masked(&dpb), ctx.top) {
            if dpb[i as usize] > 0.0 {
                o.notes.push(line(i));
            }
        }
        let sat: Vec<u32> = (0..n as u32).filter(|&i| saturated(i)).collect();
        if !sat.is_empty() {
            o.notes.push(format!(
                "tree size saturated (≥ 2^63 nodes; left out of the totals): {}",
                sat.len()
            ));
            for &i in sat.iter().take(ctx.top) {
                o.notes.push(line(i));
            }
        }
        o.notes.push("largest elaborated forms (tree nodes):".into());
        for i in top(&tree, ctx.top) {
            o.notes.push(line(i));
        }
        o.notes.push("most sharing (tree / DAG nodes):".into());
        for i in top(&sharing, ctx.top.min(10)) {
            o.notes.push(format!("  {:>12.1}x  {}", sharing[i as usize], describe(ctx, i)));
        }
        let scores = |name: &str, xs: &[f64], o: &mut Output| {
            o.decl_scores.push((
                name.into(),
                (0..n)
                    .filter(|&i| xs[i] > 0.0)
                    .map(|i| (v.nodes[i], xs[i]))
                    .collect(),
            ));
        };
        scores("tree_per_byte", &masked(&tpb), &mut o);
        scores("dag_per_byte", &masked(&dpb), &mut o);
        scores("tree_per_line", &tpl, &mut o);
        scores("tree_nodes", &tree, &mut o);
        scores("dag_nodes", &dag, &mut o);
        scores("sharing", &sharing, &mut o);
        scores(
            "depth",
            &agg.iter().map(|x| x.depth as f64).collect::<Vec<_>>(),
            &mut o,
        );
        o
    }
}
