use super::*;
use lean_graph_model::{
    DeclId, aux,
    view::{Adj, Cut, cone_visit},
};

/// The reading surface relative to a trusted base, per library.
///
/// For each root, on the raw graph (helpers counted into their parents):
///
/// - the **surface**: the statement cone (or, with `mode = "proof"`, the
///   proof cone), subjects cut, by library: declarations and lines;
/// - the **interface** of each library: its declarations that the cone
///   reaches directly from another library (what one library exposes to the
///   others), and the edge counts between libraries;
/// - **outside the base**: the same cone cut at the trusted base
///   (`--trust`, `--trust-profile`): what remains to be read and believed,
///   by library, and the trusted *frontier* it stops at.
pub struct Trust;

#[derive(Default, Clone, Copy)]
struct Tally {
    decls: u64,
    lines: u64,
}

impl Tally {
    fn add(&mut self, lines: u32) {
        self.decls += 1;
        self.lines += lines as u64;
    }
}

impl Analysis for Trust {
    fn name(&self) -> &'static str {
        "trust"
    }
    fn describe(&self) -> &'static str {
        "reading surface of each root per library, relative to a trusted base (--trust, --trust-profile): interfaces between libraries, what remains outside the base, the frontier; params subjects, mode"
    }
    fn needs_roots(&self) -> bool {
        true
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let g = ctx.graph;
        let a = self.name();
        let mut o = Output::default();
        let out = Adj::new(g, false);
        let mode = if ctx.param_str("mode", "statement") == "proof" {
            ConeMode::Proof
        } else {
            ConeMode::Statement
        };
        let subjects: Vec<DeclId> = ctx
            .param_strs("subjects")
            .iter()
            .filter_map(|s| g.decl(s))
            .collect();
        let trusted = ctx.trust.trusted().mask(g);
        let libs = ctx.trust.libraries(g);
        let nl = libs.names.len();
        let rep = |d: DeclId| aux::root(g, d);
        for &root in &ctx.roots {
            let key = metric_key(&g.key(root));
            let emit = |o: &mut Output, m: &str, x: f64| {
                o.metric(a, &format!("{key}.{m}"), x);
                if ctx.roots.len() == 1 {
                    o.metric(a, m, x);
                }
            };
            // The surface, and the edges it follows between libraries.
            let mut cross = vec![vec![0u64; nl]; nl];
            let mut entered_from: FxHashMap<DeclId, FxHashSet<DeclId>> = FxHashMap::default();
            let full = cone_visit(
                g,
                &out,
                &[root],
                mode,
                &Cut::new(g, &subjects, Vec::new()),
                |s, t| {
                    let (rs, rt) = (rep(s), rep(t));
                    let (ls, lt) = (libs.of[rs as usize], libs.of[rt as usize]);
                    if ls != lt {
                        cross[ls as usize][lt as usize] += 1;
                        entered_from.entry(rt).or_default().insert(rs);
                    }
                },
            );
            let cut = cone_visit(
                g,
                &out,
                &[root],
                mode,
                &Cut::new(g, &subjects, trusted.clone()),
                |_, _| {},
            );
            let fold = |mask: &[bool]| -> Vec<DeclId> {
                let mut v: Vec<DeclId> = (0..g.decls.len() as DeclId)
                    .filter(|&d| mask[d as usize])
                    .map(rep)
                    .collect();
                v.sort_unstable();
                v.dedup();
                v
            };
            let (full, cut) = (fold(&full), fold(&cut));
            let mut surface = vec![Tally::default(); nl];
            for &d in &full {
                surface[libs.of[d as usize] as usize].add(g.decls[d as usize].line_count());
            }
            let mut untrusted = vec![Tally::default(); nl];
            let mut frontier = vec![Tally::default(); nl];
            let mut outside = Vec::new();
            let mut stops = Vec::new();
            for &d in &cut {
                let l = libs.of[d as usize] as usize;
                if d != root && trusted[d as usize] {
                    frontier[l].add(g.decls[d as usize].line_count());
                    stops.push(d);
                } else {
                    untrusted[l].add(g.decls[d as usize].line_count());
                    outside.push(d);
                }
            }
            let mut interface = vec![0u64; nl];
            for &d in entered_from.keys() {
                interface[libs.of[d as usize] as usize] += 1;
            }
            let total = |t: &[Tally]| {
                t.iter().fold(Tally::default(), |x, y| Tally {
                    decls: x.decls + y.decls,
                    lines: x.lines + y.lines,
                })
            };
            let (s, u, f) = (total(&surface), total(&untrusted), total(&frontier));
            emit(&mut o, "surface_decls", s.decls as f64);
            emit(&mut o, "surface_lines", s.lines as f64);
            emit(&mut o, "untrusted_decls", u.decls as f64);
            emit(&mut o, "untrusted_lines", u.lines as f64);
            emit(&mut o, "frontier_decls", f.decls as f64);
            let mut order: Vec<usize> = (0..nl).filter(|&l| surface[l].decls > 0).collect();
            order.sort_by_key(|&l| std::cmp::Reverse(surface[l].decls));
            for &l in &order {
                let lib = metric_key(&libs.names[l]);
                emit(&mut o, &format!("{lib}.decls"), surface[l].decls as f64);
                emit(&mut o, &format!("{lib}.lines"), surface[l].lines as f64);
                emit(&mut o, &format!("{lib}.interface"), interface[l] as f64);
                emit(&mut o, &format!("{lib}.untrusted_decls"), untrusted[l].decls as f64);
                emit(&mut o, &format!("{lib}.untrusted_lines"), untrusted[l].lines as f64);
                emit(&mut o, &format!("{lib}.frontier"), frontier[l].decls as f64);
            }
            let base = if ctx.trust.trust.is_empty() {
                "none".to_owned()
            } else if ctx.trust.name.is_empty() {
                ctx.trust.trust.join(" ")
            } else {
                format!("{} ({})", ctx.trust.name, ctx.trust.trust.join(" "))
            };
            o.notes.push(format!(
                "{} surface of {} ({} decls, {} lines){}; trusted base: {base}",
                if mode == ConeMode::Proof { "proof" } else { "statement" },
                g.key(root),
                s.decls,
                s.lines,
                if subjects.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", subjects cut: {}",
                        subjects.iter().map(|&d| g.key(d)).collect::<Vec<_>>().join(", ")
                    )
                }
            ));
            o.notes.push(format!(
                "  {:<16} {:>7} {:>7} {:>9} | {:>9} {:>7} {:>9}",
                "library", "decls", "lines", "interface", "untrusted", "lines", "frontier"
            ));
            for &l in &order {
                o.notes.push(format!(
                    "  {:<16} {:>7} {:>7} {:>9} | {:>9} {:>7} {:>9}",
                    libs.names[l],
                    surface[l].decls,
                    surface[l].lines,
                    interface[l],
                    untrusted[l].decls,
                    untrusted[l].lines,
                    frontier[l].decls
                ));
            }
            o.notes.push(format!(
                "  {:<16} {:>7} {:>7} {:>9} | {:>9} {:>7} {:>9}",
                "total",
                s.decls,
                s.lines,
                interface.iter().sum::<u64>(),
                u.decls,
                u.lines,
                f.decls
            ));
            o.notes.push("  edges followed between libraries:".into());
            for &x in &order {
                for &y in &order {
                    if cross[x][y] > 0 {
                        o.notes.push(format!(
                            "    {} → {}: {}",
                            libs.names[x], libs.names[y], cross[x][y]
                        ));
                    }
                }
            }
            // The most-entered interface declarations of each library.
            for &l in &order {
                let mut iface: Vec<(usize, DeclId)> = entered_from
                    .iter()
                    .filter(|(d, _)| libs.of[**d as usize] as usize == l)
                    .map(|(d, from)| (from.len(), *d))
                    .collect();
                if iface.is_empty() {
                    continue;
                }
                iface.sort_by(|x, y| y.0.cmp(&x.0).then(g.key(x.1).cmp(&g.key(y.1))));
                o.notes.push(format!(
                    "  interface of {} (entered from other libraries; users):",
                    libs.names[l]
                ));
                for (n, d) in iface.iter().take(ctx.top.min(10)) {
                    o.notes.push(format!("    {n:>4}  {}", g.key(*d)));
                }
            }
            let rkey = g.key(root).into_owned();
            for &d in &stops {
                o.groups
                    .push(("trust_frontier".into(), rkey.clone(), g.key(d).into_owned(), 1.0));
            }
            for &d in &outside {
                o.groups.push((
                    "untrusted".into(),
                    rkey.clone(),
                    g.key(d).into_owned(),
                    g.decls[d as usize].line_count() as f64,
                ));
            }
        }
        o
    }
}
