use super::*;

/// Community detection compared with the folder and namespace structure.
pub struct Communities;

fn labels_by<K: std::hash::Hash + Eq>(keys: impl Iterator<Item = K>) -> Vec<u32> {
    let mut ids: FxHashMap<K, u32> = FxHashMap::default();
    keys.map(|k| {
        let n = ids.len() as u32;
        *ids.entry(k).or_insert(n)
    })
    .collect()
}

impl Analysis for Communities {
    fn name(&self) -> &'static str {
        "communities"
    }
    fn describe(&self) -> &'static str {
        "Louvain (or label propagation) communities vs modules, folders and namespaces: modularity, NMI, split modules"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let g = ctx.graph;
        let n = v.len();
        let mut o = Output::default();
        let a = self.name();
        let und = csr(v).undirected();
        let part = match ctx.param_str("algorithm", "louvain") {
            "lpa" => labels_by(
                algo::label_propagation(&und, ctx.param_usize("iterations", 50)).into_iter(),
            ),
            _ => algo::louvain(&und, ctx.param_f64("resolution", 1.0)),
        };
        let k = part.iter().copied().max().map_or(0, |x| x + 1) as usize;
        let mut sizes = vec![0usize; k];
        for &c in &part {
            sizes[c as usize] += 1;
        }
        let module_of = |x: usize| g.module_name(v.nodes[x]).to_owned();
        let folder_of = |x: usize| {
            let m = module_of(x);
            m.rsplit_once('.').map_or(m.clone(), |(p, _)| p.to_owned())
        };
        let ns_of = |x: usize, d: usize| {
            lean_graph_model::prefix(lean_graph_model::user_name(&v.decl(x as u32).name), d)
                .to_owned()
        };
        let by_module = labels_by((0..n).map(module_of));
        let by_folder = labels_by((0..n).map(folder_of));
        let by_ns2 = labels_by((0..n).map(|x| ns_of(x, 2)));
        let by_ns3 = labels_by((0..n).map(|x| ns_of(x, 3)));
        o.metric(a, "count", k as f64);
        o.metric(
            a,
            "count_ge20",
            sizes.iter().filter(|&&s| s >= 20).count() as f64,
        );
        o.metric(
            a,
            "largest",
            sizes.iter().copied().max().unwrap_or(0) as f64,
        );
        o.metric(a, "modularity", algo::modularity(&und, &part));
        o.metric(a, "modularity_modules", algo::modularity(&und, &by_module));
        o.metric(a, "modularity_folders", algo::modularity(&und, &by_folder));
        o.metric(a, "nmi_module", algo::nmi(&part, &by_module));
        o.metric(a, "nmi_folder", algo::nmi(&part, &by_folder));
        o.metric(a, "nmi_ns2", algo::nmi(&part, &by_ns2));
        o.metric(a, "nmi_ns3", algo::nmi(&part, &by_ns3));
        // Split modules: share of a module's declarations in its main community.
        let mut per: FxHashMap<ModId, FxHashMap<u32, usize>> = FxHashMap::default();
        for (x, &p) in part.iter().enumerate().take(n) {
            if let Some(m) = v.decl(x as u32).module {
                *per.entry(m).or_default().entry(p).or_default() += 1;
            }
        }
        let mut split: Vec<(f64, usize, usize, ModId)> = Vec::new();
        let mut main_comm: Vec<(ModId, f64)> = Vec::new();
        let mut share: Vec<(ModId, f64)> = Vec::new();
        for (m, cs) in &per {
            let total: usize = cs.values().sum();
            let (&mc, &best) = cs
                .iter()
                .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
                .unwrap();
            main_comm.push((*m, mc as f64));
            share.push((*m, best as f64 / total as f64));
            if total >= 10 {
                split.push((best as f64 / total as f64, cs.len(), total, *m));
            }
        }
        split.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap().then(x.3.cmp(&y.3)));
        let mean_share = if share.is_empty() {
            0.0
        } else {
            share.iter().map(|s| s.1).sum::<f64>() / share.len() as f64
        };
        o.metric(a, "mean_module_main_share", mean_share);
        // Communities spanning many folders.
        let mut span: FxHashMap<u32, FxHashSet<u32>> = FxHashMap::default();
        for x in 0..n {
            span.entry(part[x]).or_default().insert(by_folder[x]);
        }
        let mut spans: Vec<(usize, u32)> = span.iter().map(|(c, f)| (f.len(), *c)).collect();
        spans.sort_by(|x, y| y.cmp(x));
        o.notes.push(format!(
            "{k} communities, modularity {} (module partition {}); NMI vs modules {}, folders {}, namespaces(2) {}",
            format_value(algo::modularity(&und, &part)),
            format_value(algo::modularity(&und, &by_module)),
            format_value(algo::nmi(&part, &by_module)),
            format_value(algo::nmi(&part, &by_folder)),
            format_value(algo::nmi(&part, &by_ns2)),
        ));
        o.notes
            .push("most split modules (≥ 10 decls; share in main community, communities):".into());
        for (s, c, t, m) in split.iter().take(ctx.top) {
            o.notes.push(format!(
                "  {:>5.1}%  {c:>3}  of {t:>4}  {}",
                s * 100.0,
                g.modules[*m as usize].name
            ));
        }
        o.notes
            .push("communities spanning the most folders:".into());
        for (f, c) in spans.iter().take(ctx.top.min(10)) {
            // Name a community by its most common folder.
            let mut fc: FxHashMap<String, usize> = FxHashMap::default();
            for (x, &p) in part.iter().enumerate().take(n) {
                if p == *c {
                    *fc.entry(folder_of(x)).or_default() += 1;
                }
            }
            let mut fc: Vec<_> = fc.into_iter().collect();
            fc.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
            o.notes.push(format!(
                "  community {c}: {} decls over {f} folders, mostly {}",
                sizes[*c as usize],
                fc.iter()
                    .take(3)
                    .map(|(f, k)| format!("{f} ({k})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        o.decl_scores.push((
            "community".into(),
            (0..n).map(|x| (v.nodes[x], part[x] as f64)).collect(),
        ));
        o.module_scores.push(("community".into(), main_comm));
        o.module_scores.push(("main_share".into(), share));
        o
    }
}
