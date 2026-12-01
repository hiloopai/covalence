use super::*;

/// The meta-graph (Makwana's `apoc.meta.graph`): edge counts between kinds.
pub struct Meta;

impl Analysis for Meta {
    fn name(&self) -> &'static str {
        "meta"
    }
    fn describe(&self) -> &'static str {
        "meta-graph: how many edges of each kind join each pair of declaration kinds"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let mut o = Output::default();
        let label = |x: u32| {
            let d = v.decl(x);
            d.subkind().unwrap_or(d.kind.as_str())
        };
        let mut count: FxHashMap<(&str, &str, &str), usize> = FxHashMap::default();
        for s in 0..v.len() as u32 {
            for (t, km) in v.succ_kinds(s) {
                for k in EdgeKind::ALL {
                    if km & (1 << k as u8) != 0 {
                        *count.entry((label(s), k.as_str(), label(t))).or_default() += 1;
                    }
                }
            }
        }
        let mut rows: Vec<_> = count.into_iter().collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        o.notes
            .push("meta-graph (source kind -[edge]-> target kind: count):".into());
        for ((a, k, b), c) in &rows {
            o.notes.push(format!("  {a:>10} -[{k}]-> {b:<10} {c}"));
            o.groups.push((
                "meta".into(),
                format!("{a}-{k}-{b}"),
                String::new(),
                *c as f64,
            ));
        }
        o.metric(self.name(), "kind_pairs", rows.len() as f64);
        o
    }
}
