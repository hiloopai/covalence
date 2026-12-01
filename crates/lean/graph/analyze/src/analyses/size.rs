use super::*;

/// Sizes: nodes, edges, kinds, folded auxiliaries, source lines.
pub struct Size;

impl Analysis for Size {
    fn name(&self) -> &'static str {
        "size"
    }
    fn describe(&self) -> &'static str {
        "node and edge counts by kind, folded auxiliaries, source lines, expression sizes"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let mut o = Output::default();
        let a = self.name();
        o.metric(a, "decls", v.len() as f64);
        o.metric(a, "edges", v.edge_count() as f64);
        let members: u64 = v.members.iter().map(|&m| m as u64).sum();
        o.metric(a, "constants", members as f64);
        o.metric(a, "aux_folded", (members - v.len() as u64) as f64);
        let mut kinds: FxHashMap<Kind, usize> = FxHashMap::default();
        let mut sub: FxHashMap<&str, usize> = FxHashMap::default();
        let mut mods = FxHashSet::default();
        let (mut lines, mut tsize, mut vsize) = (0u64, 0u64, 0u64);
        for i in 0..v.len() as u32 {
            let d = v.decl(i);
            *kinds.entry(d.kind).or_default() += 1;
            if let Some(s) = d.subkind() {
                *sub.entry(s).or_default() += 1;
            }
            mods.insert(d.module);
            lines += lines_of(v, i);
            tsize += d.type_size as u64;
            vsize += d.value_size as u64;
        }
        for k in Kind::ALL {
            o.metric(a, k.as_str(), *kinds.get(&k).unwrap_or(&0) as f64);
        }
        for s in ["instance", "class", "structure", "projection"] {
            o.metric(a, s, *sub.get(s).unwrap_or(&0) as f64);
        }
        o.metric(
            a,
            "modules",
            mods.iter().filter(|m| m.is_some()).count() as f64,
        );
        o.metric(a, "lines", lines as f64);
        o.metric(a, "type_nodes", tsize as f64);
        o.metric(a, "value_nodes", vsize as f64);
        let (mut te, mut ve) = (0, 0);
        for &k in &v.out_kinds {
            te += (k & TYPE != 0) as usize;
            ve += (k & VALUE != 0) as usize;
        }
        o.metric(a, "type_edges", te as f64);
        o.metric(a, "value_edges", ve as f64);
        o
    }
}
