use super::*;

/// A set of module ids as a bit set.
#[derive(Clone)]
struct Bits(Vec<u64>);

impl Bits {
    fn new(n: usize) -> Bits {
        Bits(vec![0; n.div_ceil(64)])
    }
    fn set(&mut self, i: u32) {
        self.0[i as usize / 64] |= 1 << (i % 64);
    }
    fn get(&self, i: u32) -> bool {
        self.0[i as usize / 64] & (1 << (i % 64)) != 0
    }
    fn or(&mut self, o: &Bits) {
        for (a, b) in self.0.iter_mut().zip(&o.0) {
            *a |= b;
        }
    }
}

/// Imports that no declaration-level edge needs.
pub struct Imports;

impl Analysis for Imports {
    fn name(&self) -> &'static str {
        "imports"
    }
    fn describe(&self) -> &'static str {
        "module imports vs declaration uses: unused imports (no use of anything in their closure, counting extraModUses) and imports implied by others"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let g = ctx.graph;
        let v = ctx.view;
        let mut o = Output::default();
        let a = self.name();
        let nm = g.modules.len();
        let mut direct: Vec<Vec<(u32, bool)>> = vec![Vec::new(); nm];
        for &(s, t, k) in &g.imports {
            if !direct[s as usize].iter().any(|x| x.0 == t) {
                direct[s as usize].push((t, k.meta));
            }
        }
        // Transitive closures (each includes the module itself), in DFS post-order.
        let mut closure: Vec<Option<Bits>> = vec![None; nm];
        for m0 in 0..nm as u32 {
            if closure[m0 as usize].is_some() {
                continue;
            }
            let mut stack = vec![(m0, 0usize)];
            while let Some((m, i)) = stack.pop() {
                if i < direct[m as usize].len() {
                    stack.push((m, i + 1));
                    let t = direct[m as usize][i].0;
                    if closure[t as usize].is_none() {
                        stack.push((t, 0));
                    }
                } else if closure[m as usize].is_none() {
                    let mut b = Bits::new(nm);
                    b.set(m);
                    for &(t, _) in &direct[m as usize] {
                        if let Some(c) = &closure[t as usize] {
                            b.or(c);
                        }
                    }
                    closure[m as usize] = Some(b);
                }
            }
        }
        // Modules used by each module's declarations (raw graph, every edge kind).
        let mut used: Vec<FxHashSet<u32>> = vec![FxHashSet::default(); nm];
        let mut has_decls = vec![false; nm];
        for e in &g.edges {
            let (Some(sm), Some(tm)) = (
                g.decls[e.src as usize].module,
                g.decls[e.dst as usize].module,
            ) else {
                continue;
            };
            has_decls[sm as usize] = true;
            if sm != tm {
                used[sm as usize].insert(tm);
            }
        }
        for d in &g.decls {
            if let Some(m) = d.module {
                has_decls[m as usize] = true;
            }
        }
        for &(s, t) in &g.extra_mod_uses {
            used[s as usize].insert(t);
        }
        // Scope: modules hosting a view node.
        let scope: FxHashSet<u32> = (0..v.len() as u32)
            .filter_map(|x| v.decl(x).module)
            .collect();
        let (mut ndirect, mut unused, mut implied, mut umbrella, mut meta_unused, mut unknown) =
            (0, 0, 0, 0, 0, 0);
        let mut rows = Vec::new();
        let mut scoped: Vec<u32> = scope.iter().copied().collect();
        scoped.sort();
        for &m in &scoped {
            if !has_decls[m as usize] {
                umbrella += 1;
                continue;
            }
            let imps = &direct[m as usize];
            for &(i, meta) in imps {
                // `Init` is the implicit prelude of every module; `module` files merely spell it out.
                if g.modules[i as usize].name == "Init" {
                    continue;
                }
                // An import of an unscanned module (a partial build) cannot be judged.
                if !g.modules[i as usize].scanned {
                    unknown += 1;
                    continue;
                }
                ndirect += 1;
                let c = closure[i as usize].as_ref().unwrap();
                let needed = used[m as usize].iter().any(|&u| c.get(u));
                if !needed {
                    if meta {
                        meta_unused += 1;
                    } else {
                        unused += 1;
                        rows.push((m, i));
                    }
                    o.groups.push((
                        if meta {
                            "unused_meta_import"
                        } else {
                            "unused_import"
                        }
                        .into(),
                        g.modules[m as usize].name.clone(),
                        g.modules[i as usize].name.clone(),
                        1.0,
                    ));
                }
                let by_other = imps
                    .iter()
                    .any(|&(j, _)| j != i && closure[j as usize].as_ref().unwrap().get(i));
                if by_other {
                    implied += 1;
                    o.groups.push((
                        "implied_import".into(),
                        g.modules[m as usize].name.clone(),
                        g.modules[i as usize].name.clone(),
                        1.0,
                    ));
                }
            }
        }
        o.metric(a, "modules", scoped.len() as f64);
        o.metric(a, "umbrella_modules", umbrella as f64);
        o.metric(a, "direct", ndirect as f64);
        o.metric(a, "unused", unused as f64);
        o.metric(a, "unused_meta", meta_unused as f64);
        o.metric(a, "unscanned", unknown as f64);
        o.metric(
            a,
            "unused_fraction",
            if ndirect > 0 {
                unused as f64 / ndirect as f64
            } else {
                0.0
            },
        );
        o.metric(a, "implied", implied as f64);
        o.metric(
            a,
            "implied_fraction",
            if ndirect > 0 {
                implied as f64 / ndirect as f64
            } else {
                0.0
            },
        );
        o.notes.push(format!(
            "{unused} of {ndirect} direct imports (+{meta_unused} meta) are used by no declaration edge or extraModUse; {implied} are implied by another import"
        ));
        for (m, i) in rows.iter().take(ctx.top) {
            o.notes.push(format!(
                "  {}  imports  {}",
                g.modules[*m as usize].name, g.modules[*i as usize].name
            ));
        }
        o
    }
}
