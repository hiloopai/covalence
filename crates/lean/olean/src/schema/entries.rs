//! Environment-extension entries. `ModuleData.entries` holds, per persistent
//! extension, an `Array` of entries whose type is private to the extension;
//! this module has a generic printer (for exploring) and decoders for the few
//! entries the graph uses. Each decoder checks shapes and skips entries it
//! does not recognise rather than failing the module.

use crate::schema::{
    Error,
    format::Heap,
    layout::{NameId, Names},
    object::{Val, tag},
};
use std::fmt::Write as _;

/// Renders any value as a term-like string, to `depth` levels.
pub fn dump(heap: &Heap, v: Val, depth: usize) -> String {
    let mut s = String::new();
    dump_into(heap, v, depth, &mut s);
    s
}

fn dump_into(heap: &Heap, v: Val, depth: usize, out: &mut String) {
    if let Some(n) = v.unbox() {
        let _ = write!(out, "#{n}");
        return;
    }
    let Ok(o) = heap.obj(v) else {
        let _ = write!(out, "<bad {:#x}>", v.0);
        return;
    };
    if depth == 0 {
        out.push('…');
        return;
    }
    match o.tag() {
        tag::STRING => {
            let _ = write!(out, "{:?}", o.string().unwrap_or("<bad string>"));
        }
        tag::ARRAY => {
            out.push_str("#[");
            if let Ok(it) = heap.array(v) {
                for (i, e) in it.enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    if i >= 8 {
                        out.push('…');
                        break;
                    }
                    dump_into(heap, e, depth - 1, out);
                }
            }
            out.push(']');
        }
        tag::SCALAR_ARRAY => {
            let _ = write!(out, "<bytes {}>", o.sarray().map(|b| b.len()).unwrap_or(0));
        }
        tag::MPZ => {
            let _ = write!(
                out,
                "{}",
                heap.nat(v).map(|n| n.to_string()).unwrap_or_default()
            );
        }
        t if t <= tag::MAX_CTOR => {
            // Names render as names.
            if (t == 1 || t == 2) && o.num_objs() == 2 && o.cs_sz() == 8 + 16 + 8 {
                let mut names = Names::default();
                if let Ok(id) = names.decode(heap, v) {
                    let _ = write!(out, "`{}", names.get(id));
                    return;
                }
            }
            let _ = write!(out, "(c{t}");
            for i in 0..o.num_objs() {
                out.push(' ');
                match o.field(i) {
                    Ok(field) => dump_into(heap, field, depth - 1, out),
                    Err(_) => out.push_str("<bad field>"),
                }
            }
            let scalars = o.cs_sz().saturating_sub(8 + 8 * o.num_objs());
            if scalars > 0 {
                let _ = write!(out, " +{scalars}b");
            }
            out.push(')');
        }
        t => {
            let _ = write!(out, "<tag {t}>");
        }
    }
}

/// Collects every `Name` found within `depth` levels of `v` that is also a
/// constant of interest (`keep`). Used for extensions whose entries mention
/// declarations in a field we do not decode precisely.
pub fn names_within(
    heap: &Heap,
    names: &mut Names,
    v: Val,
    depth: usize,
    out: &mut Vec<NameId>,
) -> Result<(), Error> {
    if v.is_scalar() || depth == 0 {
        return Ok(());
    }
    let o = heap.obj(v)?;
    match o.tag() {
        tag::ARRAY => {
            for e in heap.array(v)? {
                names_within(heap, names, e, depth - 1, out)?;
            }
        }
        t if t <= tag::MAX_CTOR => {
            if (t == 1 || t == 2)
                && o.num_objs() == 2
                && o.cs_sz() == 8 + 16 + 8
                && let Ok(id) = names.decode(heap, v)
            {
                out.push(id);
                return Ok(());
            }
            for i in 0..o.num_objs() {
                names_within(heap, names, o.field(i)?, depth - 1, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// What the graph takes from extension entries.
#[derive(Default)]
pub struct Known {
    #[doc = "Declaration classification flags."]
    pub flags: rustc_hash::FxHashMap<NameId, u16>,
    /// `structureExt`: structure → parent structures.
    pub parents: Vec<(NameId, Vec<NameId>)>,
    /// `extraModUses`: modules used other than through declarations.
    pub extra_mod_uses: Vec<NameId>,
    /// `declRangeExt`: declaration → (line, column, end line, end column).
    pub ranges: Vec<(NameId, u32, u32, u32, u32)>,
}

impl Known {
    #[doc = "Return or compute flags of from the supplied inputs."]
    pub fn flags_of(&self, n: NameId) -> u16 {
        self.flags.get(&n).copied().unwrap_or(0)
    }
}

/// Decodes the entries of the extensions the graph uses (names as of Lean
/// 4.35; an extension that is absent or reshaped only loses its flag).
pub fn decode_known(
    heap: &Heap,
    names: &mut Names,
    entries: &[(NameId, Val)],
) -> Result<Known, Error> {
    use crate::schema::facts::flag;
    let mut k = Known::default();
    for (ext, arr) in entries {
        let ext = names.get(*ext).to_owned();
        let Ok(items) = heap.array(*arr) else {
            continue;
        };
        let items: Vec<Val> = items.collect();
        // The declaration name in field `i` of each entry (or the entry itself).
        let mut tag_names = |field: Option<usize>, bit: u16, names: &mut Names| {
            for e in &items {
                let n = match field {
                    None => Some(*e),
                    Some(i) => heap.ctor(*e, "entry").ok().and_then(|o| o.field(i).ok()),
                };
                if let Some(n) = n.and_then(|n| names.decode(heap, n).ok()) {
                    *k.flags.entry(n).or_default() |= bit;
                }
            }
        };
        match ext.as_str() {
            "Lean.noncomputableExt" => tag_names(None, flag::NONCOMPUTABLE, names),
            "Lean.auxRecExt" | "Lean.noConfusionExt" => tag_names(None, flag::AUX_RECURSOR, names),
            "Lean.classExtension" => tag_names(Some(0), flag::CLASS, names),
            "Lean.projectionFnInfoExt" => tag_names(Some(0), flag::PROJECTION, names),
            "Lean.Meta.Match.Extension.extension" => tag_names(Some(0), flag::MATCHER, names),
            "Lean.Meta.instanceExtension" => {
                // ScopedEnvExtension.Entry [InstanceEntry];
                // InstanceEntry: [keys, val, priority, globalName?, synthOrder] + attrKind
                for e in &items {
                    let Ok(mut o) = heap.ctor(*e, "InstanceEntry") else {
                        continue;
                    };
                    if o.num_objs() == 1 {
                        match o.field(0).and_then(|v| heap.ctor(v, "InstanceEntry")) {
                            Ok(inner) => o = inner,
                            Err(_) => continue,
                        }
                    }
                    if o.num_objs() < 4 {
                        continue;
                    }
                    if let Ok(Some(n)) = heap.option(o.field(3)?) {
                        let n = names.decode(heap, n)?;
                        *k.flags.entry(n).or_default() |= flag::INSTANCE;
                    }
                }
            }
            "_private.Lean.Structure.0.Lean.structureExt" => {
                // StructureInfo: [structName, fieldNames, fieldInfo, parentInfo]
                for e in &items {
                    let Ok(o) = heap.ctor(*e, "StructureInfo") else {
                        continue;
                    };
                    if o.num_objs() != 4 {
                        continue;
                    }
                    let s = names.decode(heap, o.field(0)?)?;
                    *k.flags.entry(s).or_default() |= flag::STRUCTURE;
                    let mut ps = Vec::new();
                    for p in heap.array(o.field(3)?)? {
                        // StructureParentInfo: [structName, projFn] + u8 subobject
                        let p = heap.ctor(p, "StructureParentInfo")?;
                        ps.push(names.decode(heap, p.field(0)?)?);
                    }
                    k.parents.push((s, ps));
                }
            }
            "_private.Lean.ExtraModUses.0.Lean.extraModUses" => {
                for e in &items {
                    if let Ok(o) = heap.ctor(*e, "ExtraModUse")
                        && let Ok(n) = o.field(0).and_then(|n| names.decode(heap, n))
                        && !k.extra_mod_uses.contains(&n)
                    {
                        k.extra_mod_uses.push(n);
                    }
                }
            }
            "Lean.declRangeExt" => {
                // (Name × DeclarationRanges); range: [pos, charUtf16, endPos, endCharUtf16]; Position: [line, column]
                for e in &items {
                    let r: Result<(NameId, u32, u32, u32, u32), Error> = (|| {
                        let p = heap.ctor(*e, "Prod")?;
                        let n = names.decode(heap, p.field(0)?)?;
                        let ranges = heap.ctor(p.field(1)?, "DeclarationRanges")?;
                        let range = heap.ctor(ranges.field(0)?, "DeclarationRange")?;
                        let pos = |v: Val| -> Result<(u32, u32), Error> {
                            let pos = heap.ctor(v, "Position")?;
                            Ok((
                                pos.field(0)?.unbox().unwrap_or(0) as u32,
                                pos.field(1)?.unbox().unwrap_or(0) as u32,
                            ))
                        };
                        let (a, b) = (pos(range.field(0)?)?, pos(range.field(2)?)?);
                        Ok((n, a.0, a.1, b.0, b.1))
                    })();
                    if let Ok(r) = r {
                        k.ranges.push(r);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(k)
}
