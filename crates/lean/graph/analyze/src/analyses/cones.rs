use super::*;

/// Statement and proof cones of the roots: the reading surface.
pub struct Cones;

impl Analysis for Cones {
    fn name(&self) -> &'static str {
        "cones"
    }
    fn describe(&self) -> &'static str {
        "statement cone (reading surface) vs proof cone of each root, by kind, lines, modules; param subjects"
    }
    fn needs_roots(&self) -> bool {
        true
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let mut o = Output::default();
        let a = self.name();
        let roots = local_roots(ctx);
        let subj = subjects(ctx);
        for (name, r) in &roots {
            let key = metric_key(name);
            let emit = |o: &mut Output, m: &str, x: f64| {
                o.metric(a, &format!("{key}.{m}"), x);
                if roots.len() == 1 {
                    o.metric(a, m, x);
                }
            };
            let allowed = raw_statement_mask(ctx, *r, &subj);
            for (mode, label) in [
                (ConeMode::Statement, "statement"),
                (ConeMode::Proof, "proof"),
            ] {
                let c = ConeSpec {
                    roots: &[*r],
                    mode,
                    subjects: &subj,
                    allowed: (mode == ConeMode::Statement).then_some(allowed.as_slice()),
                }
                .members(v);
                let members: Vec<u32> = (0..v.len() as u32).filter(|&i| c[i as usize]).collect();
                let mut kinds: FxHashMap<Kind, usize> = FxHashMap::default();
                let mut mods: FxHashMap<Option<ModId>, usize> = FxHashMap::default();
                let mut lines = 0;
                let mut folded = 0u64;
                for &i in &members {
                    *kinds.entry(v.decl(i).kind).or_default() += 1;
                    *mods.entry(v.decl(i).module).or_default() += 1;
                    lines += lines_of(v, i);
                    folded += v.members[i as usize] as u64;
                }
                emit(&mut o, &format!("{label}_decls"), members.len() as f64);
                emit(&mut o, &format!("{label}_constants"), folded as f64);
                emit(
                    &mut o,
                    &format!("{label}_defs"),
                    *kinds.get(&Kind::Def).unwrap_or(&0) as f64,
                );
                emit(
                    &mut o,
                    &format!("{label}_theorems"),
                    *kinds.get(&Kind::Theorem).unwrap_or(&0) as f64,
                );
                emit(
                    &mut o,
                    &format!("{label}_inductives"),
                    *kinds.get(&Kind::Inductive).unwrap_or(&0) as f64,
                );
                emit(&mut o, &format!("{label}_lines"), lines as f64);
                emit(&mut o, &format!("{label}_modules"), mods.len() as f64);
                if mode == ConeMode::Statement {
                    o.notes.push(format!(
                        "reading surface of {name}{}: {} decls ({} defs, {} inductives), {lines} lines, {} modules",
                        if subj.is_empty() {
                            String::new()
                        } else {
                            format!(" (subjects cut: {})", subj.iter().map(|&s| ctx.name(s)).collect::<Vec<_>>().join(", "))
                        },
                        members.len(),
                        kinds.get(&Kind::Def).unwrap_or(&0),
                        kinds.get(&Kind::Inductive).unwrap_or(&0),
                        mods.len()
                    ));
                    let mut by_mod: Vec<(usize, &str)> = mods
                        .iter()
                        .map(|(m, c)| {
                            (
                                *c,
                                m.map_or("(external)", |m| {
                                    ctx.graph.modules[m as usize].name.as_str()
                                }),
                            )
                        })
                        .collect();
                    by_mod.sort_by(|x, y| y.cmp(x));
                    for (c, m) in by_mod.iter().take(ctx.top) {
                        o.notes.push(format!("  {c:>5}  {m}"));
                    }
                    for &i in &members {
                        o.groups.push((
                            "statement_cone".into(),
                            name.clone(),
                            ctx.name(i),
                            1.0,
                        ));
                    }
                } else {
                    o.notes.push(format!(
                        "proof cone of {name}: {} decls ({} theorems, {} defs), {lines} lines, {} modules",
                        members.len(),
                        kinds.get(&Kind::Theorem).unwrap_or(&0),
                        kinds.get(&Kind::Def).unwrap_or(&0),
                        mods.len()
                    ));
                }
            }
        }
        if roots.is_empty() {
            o.notes.push("cones: no roots in the view".into());
        }
        o
    }
}
