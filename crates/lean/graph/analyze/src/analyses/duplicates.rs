use super::*;

/// Duplicate statements and definitions (equal `lcm1` shape hashes).
pub struct Duplicates;

impl Analysis for Duplicates {
    fn name(&self) -> &'static str {
        "duplicates"
    }
    fn describe(&self) -> &'static str {
        "declarations with identical statements (type hash) or definitions (type and value hash); param min_size"
    }
    fn run(&self, ctx: &mut Ctx) -> Output {
        let v = ctx.view;
        let mut o = Output::default();
        let a = self.name();
        let min = ctx.param_usize("min_size", 8) as u32;
        let mut stmt: FxHashMap<u128, Vec<u32>> = FxHashMap::default();
        let mut defs: FxHashMap<(u128, u128), Vec<u32>> = FxHashMap::default();
        for x in 0..v.len() as u32 {
            let d = v.decl(x);
            if d.aux.is_some()
                || d.kind == Kind::External
                || d.kind == Kind::Ctor
                || d.kind == Kind::Recursor
            {
                continue;
            }
            let Some(th) = d.type_hash else { continue };
            if d.kind == Kind::Theorem && d.type_size >= min {
                stmt.entry(th).or_default().push(x);
            }
            if matches!(d.kind, Kind::Def | Kind::Opaque)
                && d.type_size + d.value_size >= min
                && let Some(vh) = d.value_hash
            {
                defs.entry((th, vh)).or_default().push(x);
            }
        }
        let report = |o: &mut Output, label: &str, groups: Vec<Vec<u32>>| {
            let mut groups: Vec<Vec<u32>> = groups.into_iter().filter(|g| g.len() > 1).collect();
            for g in groups.iter_mut() {
                g.sort_by_key(|x| ctx.name(*x));
            }
            groups.sort_by(|x, y| {
                let sx = v.decl(x[0]).type_size + v.decl(x[0]).value_size;
                let sy = v.decl(y[0]).type_size + v.decl(y[0]).value_size;
                (y.len(), sy)
                    .cmp(&(x.len(), sx))
                    .then(ctx.name(x[0]).cmp(&ctx.name(y[0])))
            });
            o.metric(a, &format!("{label}_groups"), groups.len() as f64);
            o.metric(
                a,
                &format!("{label}_extra"),
                groups.iter().map(|g| g.len() - 1).sum::<usize>() as f64,
            );
            o.notes.push(format!(
                "{} {label} duplicate groups; largest:",
                groups.len()
            ));
            for (i, g) in groups.iter().enumerate() {
                if i < ctx.top {
                    let shown: Vec<String> = g.iter().take(4).map(|&x| ctx.name(x)).collect();
                    let more = if g.len() > 4 {
                        format!(" (+{} more)", g.len() - 4)
                    } else {
                        String::new()
                    };
                    o.notes.push(format!("  {}{more}", shown.join(" = ")));
                }
                for &x in g {
                    o.groups.push((
                        label.to_owned(),
                        format!("{label}{i}"),
                        ctx.name(x),
                        g.len() as f64,
                    ));
                }
            }
        };
        report(&mut o, "statement", stmt.into_values().collect());
        report(&mut o, "definition", defs.into_values().collect());
        o
    }
}
